//! Configuration. Layers, each overriding the one before: `GLOBAL_Section__Key` environment variables, `appsettings.json`,
//! `Section__Key`, `DOTNET_Section__Key`, and `Section__Key_FILE` secrets. Anything invalid fails startup.
use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

const MAX_SECONDS: u32 = 31_536_000;

#[derive(Debug, PartialEq)]
pub struct Config {
    pub port: u16,
    pub redis: String,
    /// Prefix of every Redis key, so several environments can share a Redis.
    pub key_prefix: String,
    /// How long an answer is fresh when neither the route nor the upstream says.
    pub default_ttl: Duration,
    /// How long after that it may still be served.
    pub stale_while_revalidate: Duration,
    pub upstream_timeout: Duration,
}

/// Flat settings, keyed like `cache:keyprefix`. Keys are case-insensitive.
#[derive(Default)]
pub struct Settings(BTreeMap<String, String>);

impl Settings {
    /// From the process environment and `appsettings.json` in the working directory (`/app` in the image).
    pub fn load() -> Result<Self> {
        let text = |v: std::ffi::OsString| v.into_string().ok();
        Self::layered(std::env::vars_os().filter_map(|(k, v)| Some((text(k)?, text(v)?))).collect(), Path::new("appsettings.json"))
    }

    fn layered(env: Vec<(String, String)>, file: &Path) -> Result<Self> {
        let mut settings = Self::default();
        let prefixed = |prefix: &'static str| env.iter().filter_map(move |(k, v)| Some((k.strip_prefix(prefix)?, v)));
        prefixed("GLOBAL_").for_each(|(k, v)| settings.set(k, v));
        if file.exists() {
            let name = || format!("Config file {}", file.display());
            let json = std::fs::read_to_string(file).with_context(name)?;
            settings.add_json("", &serde_json::from_str(json.trim_start_matches('\u{feff}')).with_context(name)?);
        }
        prefixed("").for_each(|(k, v)| settings.set(k, v));
        prefixed("DOTNET_").for_each(|(k, v)| settings.set(k, v));
        // Only names with a section: others, such as SSL_CERT_FILE, are not ours.
        for (name, path) in env.iter().filter(|(k, _)| k.contains("__")) {
            if let Some(key) = name.strip_suffix("_FILE") {
                let secret = std::fs::read_to_string(path).with_context(|| format!("{name} points at {path}"))?;
                settings.set(key.strip_prefix("DOTNET_").unwrap_or(key), secret.trim());
            }
        }
        Ok(settings)
    }

    /// `key` uses `__` or `:` between its parts.
    pub fn set(&mut self, key: &str, value: &str) {
        self.0.insert(key.replace("__", ":").to_lowercase(), value.to_owned());
    }

    fn add_json(&mut self, key: &str, value: &Value) {
        match value {
            Value::Object(fields) if key.is_empty() => fields.iter().for_each(|(name, v)| self.add_json(name, v)),
            Value::Object(fields) => fields.iter().for_each(|(name, v)| self.add_json(&format!("{key}:{name}"), v)),
            Value::String(s) => self.set(key, s),
            Value::Null | Value::Array(_) => {} // no setting is a list
            other => self.set(key, &other.to_string()),
        }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(&key.to_lowercase()).map(String::as_str)
    }

    fn seconds(&self, key: &str, default: u32, min: u32, max: u32) -> Result<Duration> {
        let seconds = match self.get(key) {
            None => default,
            Some(value) => match value.trim().parse() {
                Ok(n) if (min..=max).contains(&n) => n,
                _ => bail!("{key} must be a number from {min} to {max}, not '{value}'"),
            },
        };
        Ok(Duration::from_secs(seconds.into()))
    }
}

impl Config {
    pub fn parse(s: &Settings) -> Result<Self> {
        let redis = s.get("ConnectionStrings:Redis").filter(|r| !r.trim().is_empty());
        let key_prefix = s.get("Cache:KeyPrefix").unwrap_or("plat-cache:");
        ensure!(
            !key_prefix.is_empty() && key_prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b)),
            "Cache:KeyPrefix must match [A-Za-z0-9:_-]+, not '{key_prefix}'"
        );
        Ok(Self {
            port: port(s.get("ASPNETCORE_HTTP_PORTS"))?,
            redis: redis
                .context("ConnectionStrings:Redis is required (env var ConnectionStrings__Redis, e.g. 'redis:6379,abortConnect=false')")?
                .to_owned(),
            key_prefix: key_prefix.to_owned(),
            default_ttl: s.seconds("Cache:DefaultTtlSeconds", 30, 1, MAX_SECONDS)?,
            stale_while_revalidate: s.seconds("Cache:StaleWhileRevalidateSeconds", 60, 0, MAX_SECONDS)?,
            upstream_timeout: s.seconds("Cache:UpstreamTimeoutSeconds", 10, 1, 3600)?,
        })
    }
}

/// The first of `ASPNETCORE_HTTP_PORTS`, which may be a `;`-separated list.
pub fn port(setting: Option<&str>) -> Result<u16> {
    let first = setting.and_then(|ports| ports.split(';').next()).map(str::trim).filter(|p| !p.is_empty());
    first.map_or(Ok(8080), |p| p.parse().with_context(|| format!("ASPNETCORE_HTTP_PORTS must be a port, not '{p}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REDIS: (&str, &str) = ("ConnectionStrings__Redis", "redis:6379");

    /// What the service reads from these environment variables and this `appsettings.json`.
    fn load(env: &[(&str, &str)], json: Option<&str>) -> Result<Config> {
        let dir = std::env::temp_dir().join(format!("http-rediscache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let file = dir.join("appsettings.json");
        json.map(|j| std::fs::write(&file, j)).transpose()?;
        let settings = Settings::layered(env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), &file);
        std::fs::remove_dir_all(&dir)?;
        Config::parse(&settings?)
    }

    fn error(env: &[(&str, &str)]) -> String {
        format!("{:#}", load(env, None).unwrap_err())
    }

    #[test]
    fn starts_with_nothing_but_a_redis_connection_string_and_applies_every_documented_default() {
        let expected = Config {
            port: 8080,
            redis: "redis:6379".into(),
            key_prefix: "plat-cache:".into(),
            default_ttl: Duration::from_secs(30),
            stale_while_revalidate: Duration::from_secs(60),
            upstream_timeout: Duration::from_secs(10),
        };
        assert_eq!(load(&[REDIS], None).unwrap(), expected);
    }

    #[test]
    fn a_global_variable_alone_is_read() {
        assert_eq!(load(&[("GLOBAL_ConnectionStrings__Redis", "global")], None).unwrap().redis, "global");
    }

    #[test]
    fn appsettings_beats_global() {
        let json = r#"{ "ConnectionStrings": { "Redis": "file" }, "Cache": { "DefaultTtlSeconds": 7 } }"#;
        let config = load(&[("GLOBAL_ConnectionStrings__Redis", "global")], Some(json)).unwrap();
        assert_eq!((config.redis.as_str(), config.default_ttl.as_secs()), ("file", 7));
    }

    #[test]
    fn a_plain_variable_beats_appsettings_and_dotnet_beats_both_and_global() {
        let json = Some(r#"{ "ConnectionStrings": { "Redis": "file" } }"#);
        assert_eq!(load(&[("CONNECTIONSTRINGS__REDIS", "plain")], json).unwrap().redis, "plain");
        let all = [
            ("DOTNET_ConnectionStrings__Redis", "dotnet"),
            ("ConnectionStrings__Redis", "plain"),
            ("GLOBAL_ConnectionStrings__Redis", "g"),
        ];
        assert_eq!(load(&all, json).unwrap().redis, "dotnet");
    }

    #[test]
    fn dotnet_prefixed_variables_configure_the_service() {
        let env = [("DOTNET_ConnectionStrings__Redis", "r"), ("DOTNET_Cache__KeyPrefix", "from-dotnet-env:")];
        assert_eq!(load(&env, None).unwrap().key_prefix, "from-dotnet-env:");
    }

    #[test]
    fn a_file_variable_supplies_a_secret_from_a_mounted_file() {
        let secret = std::env::temp_dir().join(format!("secret-{}", uuid::Uuid::new_v4()));
        std::fs::write(&secret, "mounted\n").unwrap();
        for name in ["ConnectionStrings__Redis_FILE", "DOTNET_ConnectionStrings__Redis_FILE"] {
            let config = load(&[("DOTNET_ConnectionStrings__Redis", "plain"), (name, secret.to_str().unwrap())], None);
            assert_eq!(config.unwrap().redis, "mounted");
        }
        std::fs::remove_file(secret).unwrap();
        assert!(error(&[("ConnectionStrings__Redis_FILE", "/nope")]).contains("ConnectionStrings__Redis_FILE points at /nope"));
        assert!(load(&[REDIS, ("SSL_CERT_FILE", "/nope")], None).is_ok(), "not a setting");
    }

    #[test]
    fn a_missing_redis_connection_string_fails_startup_and_names_the_setting() {
        assert!(error(&[]).contains("ConnectionStrings:Redis"));
        assert!(error(&[("ConnectionStrings__Redis", " ")]).contains("ConnectionStrings:Redis"));
    }

    #[test]
    fn invalid_options_fail_fast_at_startup() {
        for (name, value) in [
            ("Cache__KeyPrefix", "has spaces!"),
            ("Cache__KeyPrefix", ""),
            ("Cache__DefaultTtlSeconds", "0"),
            ("Cache__DefaultTtlSeconds", ""),
            ("Cache__StaleWhileRevalidateSeconds", "-1"),
            ("Cache__UpstreamTimeoutSeconds", "0"),
            ("Cache__UpstreamTimeoutSeconds", "3601"),
            ("ASPNETCORE_HTTP_PORTS", "http"),
        ] {
            let error = error(&[REDIS, (name, value)]);
            assert!(error.contains(&name.replace("__", ":")), "{name}={value}: {error}");
        }
    }

    // The configuration is the public API of a container, so the README has to list all of it.
    #[test]
    fn the_readme_states_every_setting_and_its_default() {
        let readme = include_str!("../README.md");
        for (name, default) in [
            ("ConnectionStrings__Redis", "_(required)_"),
            ("Cache__DefaultTtlSeconds", "`30`"),
            ("Cache__StaleWhileRevalidateSeconds", "`60`"),
            ("Cache__UpstreamTimeoutSeconds", "`10`"),
            ("Cache__KeyPrefix", "`plat-cache:`"),
            ("ASPNETCORE_HTTP_PORTS", "`8080`"),
        ] {
            let row = readme.lines().find(|l| l.starts_with(&format!("| `{name}` |"))).unwrap_or_else(|| panic!("no row for {name}"));
            assert!(row.contains(default), "the row for {name} must show its default {default}: {row}");
        }
    }
}
