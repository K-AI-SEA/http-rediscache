//! Cached answers in Redis: the body at `{key}:b`, and `{stored at}|{ttl}|{content type}` at `{key}:m`.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use redis::{
    AsyncConnectionConfig, Client, ConnectionAddr, ConnectionInfo, FromRedisValue, IntoConnectionInfo, RedisConnectionInfo,
    aio::{ConnectionManager, ConnectionManagerConfig},
};
use tracing::{Instrument, field::Empty, info_span};

/// How long Redis keeps an entry after its ttl, so that it can still be served as stale.
const KEPT_AFTER_TTL: u64 = 300;
/// 100 ns ticks since the year 1, the unit in which entries say when they were stored.
const TICKS_PER_SECOND: i64 = 10_000_000;
const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

pub struct Store {
    connection: ConnectionManager,
}

pub struct Entry {
    pub body: Bytes,
    pub meta: Meta,
}

#[derive(Debug, PartialEq)]
pub struct Meta {
    pub stored_at: i64,
    pub ttl: i64,
    pub content_type: String,
}

impl Store {
    /// Unless the connection string has `abortConnect=false`, Redis must be up now.
    pub async fn connect(connection_string: &str) -> Result<Self> {
        let options = Options::parse(connection_string).context("ConnectionStrings:Redis")?;
        let client = Client::open(options.info)?;
        if options.must_be_up {
            let config = AsyncConnectionConfig::new()
                .set_connection_timeout(Some(options.connect_timeout))
                .set_response_timeout(Some(options.response_timeout));
            let mut connection = client
                .get_multiplexed_async_connection_with_config(&config)
                .await
                .context("Cannot connect to Redis (abortConnect=false in ConnectionStrings:Redis starts without it)")?;
            let _: String = redis::cmd("PING").query_async(&mut connection).await?;
        }
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(options.connect_timeout))
            .set_response_timeout(Some(options.response_timeout))
            .set_number_of_retries(1)
            .set_max_delay(Duration::from_secs(1));
        Ok(Self { connection: ConnectionManager::new_lazy_with_config(client, config)? })
    }

    pub async fn ping(&self) -> Result<()> {
        Ok(redis::cmd("PING").query_async(&mut self.connection.clone()).await?)
    }

    pub async fn get(&self, key: &str) -> Result<Option<Entry>> {
        let mut command = redis::cmd("MGET");
        command.arg(format!("{key}:b")).arg(format!("{key}:m"));
        let mut connection = self.connection.clone();
        let (body, meta): (Option<Bytes>, Option<String>) = traced("MGET", command.query_async(&mut connection)).await?;
        Ok(body.zip(meta).and_then(|(body, meta)| Some(Entry { body, meta: Meta::parse(&meta)? })))
    }

    pub async fn set(&self, key: &str, body: &Bytes, content_type: &str, ttl: u64) -> Result<()> {
        let meta = Meta { stored_at: now(), ttl: ttl as i64, content_type: content_type.to_owned() }.to_string();
        let expiry = ttl + KEPT_AFTER_TTL;
        let mut both = redis::pipe();
        both.atomic(); // a reader never sees the body of one answer with the meta of another
        both.cmd("SET").arg(format!("{key}:b")).arg(&body[..]).arg("EX").arg(expiry).ignore();
        both.cmd("SET").arg(format!("{key}:m")).arg(meta).arg("EX").arg(expiry).ignore();
        let mut connection = self.connection.clone();
        Ok(traced("SET", both.query_async(&mut connection)).await?)
    }
}

async fn traced<T: FromRedisValue>(operation: &'static str, call: impl Future<Output = redis::RedisResult<T>>) -> redis::RedisResult<T> {
    let span = info_span!(
        "redis",
        otel.name = operation,
        otel.kind = "client",
        otel.status_code = Empty,
        db.system.name = "redis",
        db.operation.name = operation,
    );
    let result = call.instrument(span.clone()).await;
    if result.is_err() {
        span.record("otel.status_code", "ERROR");
    }
    result
}

/// The time now, in ticks.
pub fn now() -> i64 {
    UNIX_EPOCH_TICKS + (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() / 100) as i64
}

/// Which way to serve an entry.
#[derive(Debug, PartialEq)]
pub enum Freshness {
    Fresh,
    Stale,
    Expired,
}

impl Meta {
    /// Also gives the age in seconds. Another replica's clock may be ahead, so it can be before the entry was stored.
    pub fn freshness(&self, now: i64, stale_for: Duration) -> (Freshness, u64) {
        let age = now.saturating_sub(self.stored_at);
        let fresh_for = self.ttl.saturating_mul(TICKS_PER_SECOND);
        let stale_for = stale_for.as_secs() as i64 * TICKS_PER_SECOND;
        let freshness = match age {
            _ if age < fresh_for => Freshness::Fresh,
            _ if age < fresh_for.saturating_add(stale_for) => Freshness::Stale,
            _ => Freshness::Expired,
        };
        (freshness, (age.max(0) / TICKS_PER_SECOND) as u64)
    }

    fn parse(s: &str) -> Option<Self> {
        let mut parts = s.splitn(3, '|');
        let mut next = || parts.next().filter(|p| !p.is_empty());
        Some(Self { stored_at: next()?.parse().ok()?, ttl: next()?.parse().ok()?, content_type: next()?.to_owned() })
    }
}

impl std::fmt::Display for Meta {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}|{}|{}", self.stored_at, self.ttl, self.content_type)
    }
}

struct Options {
    info: ConnectionInfo,
    must_be_up: bool,
    connect_timeout: Duration,
    response_timeout: Duration,
}

/// StackExchange.Redis options that tune that client, or describe what this one does anyway.
const IGNORED: [&str; 21] = [
    "allowadmin",
    "channelprefix",
    "checkcertificaterevocation",
    "configchannel",
    "configcheckseconds",
    "connectretry",
    "heartbeatconsistencychecks",
    "heartbeatinterval",
    "highintegrity",
    "keepalive",
    "name",
    "preserveasyncorder",
    "protocol",
    "resolvedns",
    "responsetimeout",
    "setclientlibrary",
    "sslprotocols",
    "tiebreaker",
    "version",
    "writebuffer",
    "defaultversion",
];

impl Options {
    /// A `redis://` or `rediss://` URL, or the StackExchange.Redis form: `host:port,password=...,ssl=true`.
    fn parse(s: &str) -> Result<Self> {
        let default = Duration::from_secs(5);
        let mut parsed = Self {
            info: ConnectionAddr::Tcp(String::new(), 0).into_connection_info()?,
            must_be_up: true,
            connect_timeout: default,
            response_timeout: default,
        };
        if s.contains("://") {
            parsed.info = s.trim().into_connection_info()?;
            return Ok(parsed);
        }
        let (options, hosts): (Vec<_>, Vec<_>) = s.split(',').map(str::trim).filter(|p| !p.is_empty()).partition(|p| p.contains('='));
        let [host] = hosts[..] else { bail!("must name exactly one host: clusters, replicas and Sentinel are not supported") };
        let (mut settings, mut tls) = (RedisConnectionInfo::default(), false);
        for (key, value) in options.iter().filter_map(|o| o.split_once('=')) {
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            // The value may be the password under a mistyped name, so no message shows it.
            let millis = || value.parse().map(Duration::from_millis).with_context(|| format!("{key} must be a number of milliseconds"));
            let flag = || match value.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Ok(true),
                "false" | "no" | "off" | "0" => Ok(false),
                _ => bail!("{key} must be true or false"),
            };
            match key.as_str() {
                "password" => settings = settings.set_password(value),
                "user" => settings = settings.set_username(value),
                "defaultdatabase" => settings = settings.set_db(value.parse().context("defaultDatabase must be a number")?),
                "ssl" => tls = flag()?,
                "abortconnect" => parsed.must_be_up = flag()?,
                "connecttimeout" => parsed.connect_timeout = millis()?,
                "asynctimeout" | "synctimeout" => parsed.response_timeout = millis()?,
                "sslhost" | "servicename" | "proxy" | "tunnel" => bail!("{key} is not supported"),
                _ => ensure!(key.starts_with('$') || IGNORED.contains(&key.as_str()), "unknown option '{key}'"),
            }
        }
        let default_port = if tls { 6380 } else { 6379 };
        let (host, port) = match host.rsplit_once(':') {
            Some((name, port)) if !name.contains(':') || name.ends_with(']') => {
                (name, port.parse().with_context(|| format!("'{port}' is not a port"))?)
            }
            _ => (host, default_port),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
        let address =
            if tls { ConnectionAddr::TcpTls { host, port, insecure: false, tls_params: None } } else { ConnectionAddr::Tcp(host, port) };
        parsed.info = address.into_connection_info()?.set_redis_settings(settings);
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_format_roundtrips() {
        // 2026-05-04T10:30:00Z, as DateTimeOffset.UtcTicks.
        let meta = Meta { stored_at: 639_134_874_000_000_000, ttl: 120, content_type: "application/json; charset=utf-8".into() };
        assert_eq!(meta.to_string(), "639134874000000000|120|application/json; charset=utf-8");
        assert_eq!(Meta::parse(&meta.to_string()), Some(meta));
        assert_eq!(Meta::parse("1|2|a|b").unwrap().content_type, "a|b");
    }

    #[test]
    fn meta_format_rejects_malformed_input() {
        for raw in ["garbage", "123|", "|0|x", "1|2|", "1|2", "x|2|y"] {
            assert_eq!(Meta::parse(raw), None, "{raw}");
        }
    }

    #[test]
    fn an_entry_is_fresh_then_stale_then_expired() {
        let meta = Meta { stored_at: 1000 * TICKS_PER_SECOND, ttl: 10, content_type: "a".into() };
        let at = |tenths: i64| meta.freshness(meta.stored_at + tenths * TICKS_PER_SECOND / 10, Duration::from_secs(5));
        assert_eq!(at(-20), (Freshness::Fresh, 0));
        assert_eq!(at(99), (Freshness::Fresh, 9));
        assert_eq!(at(100), (Freshness::Stale, 10));
        assert_eq!(at(149), (Freshness::Stale, 14));
        assert_eq!(at(150), (Freshness::Expired, 15));
    }

    fn options(s: &str) -> Options {
        Options::parse(s).unwrap_or_else(|e| panic!("{s}: {e:#}"))
    }

    #[test]
    fn connection_strings_of_stackexchange_redis_are_read() {
        let o = options("redis-cache:6379,abortConnect=false");
        assert_eq!((o.info.addr().to_string().as_str(), o.must_be_up), ("redis-cache:6379", false));

        let o = options("r,password=a=b,user=u,ssl=True,defaultDatabase=3,connectTimeout=100,syncTimeout=200,allowAdmin=true,$CONFIG=");
        assert!(matches!(o.info.addr(), ConnectionAddr::TcpTls { host, port: 6380, insecure: false, .. } if host == "r"));
        assert_eq!((o.info.redis_settings().password(), o.info.redis_settings().username()), (Some("a=b"), Some("u")));
        assert_eq!((o.info.redis_settings().db(), o.must_be_up), (3, true));
        assert_eq!((o.connect_timeout.as_millis(), o.response_timeout.as_millis()), (100, 200));

        for (s, address) in [("r", "r:6379"), ("[::1]:7", "::1:7"), ("::1", "::1:6379"), ("redis://r:8/1", "r:8")] {
            assert_eq!(options(s).info.addr().to_string(), address);
        }
    }

    #[test]
    fn a_connection_string_that_cannot_be_honoured_fails_without_showing_its_values() {
        for (s, expected) in [
            ("a:1,b:2", "exactly one host"),
            ("password=x", "exactly one host"),
            ("r,serviceName=secret", "servicename is not supported"),
            ("r,pasword=secret", "unknown option 'pasword'"),
            ("r,ssl=secret", "ssl must be true or false"),
            ("r:x", "'x' is not a port"),
        ] {
            let error = format!("{:#}", Options::parse(s).err().unwrap());
            assert!(error.contains(expected) && !error.contains("secret"), "{error}");
        }
    }
}
