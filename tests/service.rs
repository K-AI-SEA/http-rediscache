//! End to end: the real service, a real Redis and a stub upstream. What single requests do is in golden/requests.json.
mod common;

use std::time::Duration;

use common::*;
use http_rediscache::config::{Config, Settings};

#[tokio::test]
async fn first_call_is_a_miss_and_the_second_is_a_hit_without_touching_the_upstream() {
    let t = Test::start(&[]).await;
    let first = t.http.get(t.cache_url("/thing", "")).send().await.unwrap();
    assert_eq!((&first.headers()["x-cache"], &first.headers()["age"]), (&"MISS".parse().unwrap(), &"0".parse().unwrap()));
    assert_eq!(first.text().await.unwrap(), "v1");
    let second = t.http.get(t.cache_url("/thing", "")).send().await.unwrap();
    assert!(second.headers()["age"].to_str().unwrap().parse::<u64>().unwrap() < 5);
    assert_eq!(second.headers()["x-cache"], "HIT");
    assert_eq!(second.text().await.unwrap(), "v1");
    assert_eq!(t.requests().len(), 1);
}

#[tokio::test]
async fn an_expired_entry_is_served_stale_and_a_background_refresh_replaces_it() {
    let t = Test::start(&[]).await;
    assert_eq!(t.get("/swr", "&ttl=1").await, reply("MISS", "v1"));
    let stale = until("the ttl", async || Some(t.get("/swr", "&ttl=1").await).filter(|r| r.0 != "HIT")).await;
    assert_eq!(stale, reply("STALE", "v1"));
    let fresh = until("the refresh", async || Some(t.get("/swr", "&ttl=1").await).filter(|r| r.1 != "v1")).await;
    assert_eq!(fresh.0, "HIT");
}

#[tokio::test]
async fn past_the_stale_window_the_next_call_is_a_miss_that_hits_the_upstream() {
    let t = Test::start(&[("Cache__StaleWhileRevalidateSeconds", "0")]).await;
    assert_eq!(t.get("/expire", "&ttl=1").await, reply("MISS", "v1"));
    let next = until("the ttl", async || Some(t.get("/expire", "&ttl=1").await).filter(|r| r.0 != "HIT")).await;
    assert_eq!(next, reply("MISS", "v2"));
    assert_eq!(t.requests().len(), 2);
}

#[tokio::test]
async fn stale_serving_for_post_never_refreshes_in_the_background() {
    let t = Test::start(&[]).await;
    let post = async || t.post("/post-swr", "&ttl=1&cacheVar=k", r#"{"k":"1"}"#).await;
    assert_eq!(post().await, reply("MISS", "v1"));
    let stale = until("the ttl", async || Some(post().await).filter(|r| r.0 != "HIT")).await;
    assert_eq!(stale, reply("STALE", "v1"));
    tokio::time::sleep(Duration::from_millis(300)).await; // time for a refresh that must not come
    assert_eq!(t.requests().len(), 1);
}

#[tokio::test]
async fn upstream_errors_pass_through_and_are_never_cached() {
    let t = Test::start(&[]).await;
    assert_eq!(t.http.get(t.cache_url("/503", "")).send().await.unwrap().status(), 503);
    assert_eq!(t.get("/503", "").await, reply("MISS", "v2"));
}

#[tokio::test]
async fn a_client_no_cache_request_bypasses_the_cache_and_refreshes_it() {
    let t = Test::start(&[]).await;
    t.get("/fresh", "").await;
    assert_eq!(t.get("/fresh", "").await, reply("HIT", "v1"));
    let bypass = t.http.get(t.cache_url("/fresh", "")).header("cache-control", "no-cache");
    assert_eq!(t.send(bypass).await, reply("MISS", "v2"));
    assert_eq!(t.get("/fresh", "").await, reply("HIT", "v2"));
}

#[tokio::test]
async fn only_query_params_named_by_cache_var_split_the_cache() {
    let t = Test::start(&[]).await;
    assert_eq!(t.get("/nav", "&cacheVar=type&type=Racing&page=1").await, reply("MISS", "v1"));
    assert_eq!(t.get("/nav", "&cacheVar=type&type=Sport&page=1").await, reply("MISS", "v2"));
    assert_eq!(t.get("/nav", "&cacheVar=type&type=Racing&page=2").await, reply("HIT", "v1"));
    assert_eq!(t.requests()[0].target, "/nav?type=Racing&page=1");
}

#[tokio::test]
async fn only_headers_named_by_cache_header_split_the_cache_and_all_headers_are_forwarded() {
    let t = Test::start(&[]).await;
    let send = async |user: &str, trace: &str| {
        t.send(t.http.get(t.cache_url("/me", "&cacheHeader=X-User")).header("X-User", user).header("X-Trace", trace)).await
    };
    assert_eq!(send("alice", "t1").await, reply("MISS", "v1"));
    assert_eq!(send("bob", "t1").await, reply("MISS", "v2"));
    assert_eq!(send("alice", "t2").await, reply("HIT", "v1"));
    let seen = &t.requests()[0].headers;
    assert_eq!((&seen["x-trace"], &seen["host"]), (&"t1".parse().unwrap(), &t.upstream["http://".len()..].parse().unwrap()));
}

#[tokio::test]
async fn a_json_body_is_forwarded_and_its_cache_var_fields_key_the_entry() {
    let t = Test::start(&[]).await;
    let post = async |json: &str| t.post("/search", "&cacheVar=brand", json).await;
    assert_eq!(post(r#"{"brand":"a","q":1}"#).await, reply("MISS", "v1"));
    assert_eq!(post(r#"{"brand":"b","q":1}"#).await, reply("MISS", "v2"));
    assert_eq!(post(r#"{"brand":"a","q":999}"#).await, reply("HIT", "v1"));
    let seen = &t.requests()[0];
    assert_eq!(
        (seen.method.as_str(), &seen.body[..], &seen.headers["content-type"]),
        ("POST", &br#"{"brand":"a","q":1}"#[..], &"application/json".parse().unwrap())
    );
}

#[tokio::test]
async fn an_unreachable_upstream_is_a_502() {
    let t = Test::start(&[]).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // closed again at once
    assert_eq!(t.send(t.http.get(format!("{}/cache?url={closed}/x", t.url))).await, reply("502", "upstream unavailable"));
}

#[tokio::test]
async fn an_upstream_slower_than_the_timeout_is_a_502() {
    let t = Test::start(&[("Cache__UpstreamTimeoutSeconds", "1")]).await;
    assert_eq!(t.get("/slow", "").await, reply("502", "upstream unavailable"));
}

#[tokio::test]
async fn a_compressing_upstream_is_cached_and_served_as_readable_content() {
    let t = Test::start(&[]).await;
    for state in ["MISS", "HIT"] {
        let request = t.http.get(t.cache_url("/gzip", "")).header("accept-encoding", "gzip");
        assert_eq!(t.send(request).await, reply(state, "hello compressed world"));
    }
}

#[tokio::test]
async fn an_upstreams_cookies_are_not_kept_for_the_next_caller() {
    let t = Test::start(&[]).await;
    t.get("/cookie", "").await;
    t.get("/other", "").await;
    assert_eq!(t.requests()[1].headers.get("cookie"), None);
}

#[tokio::test]
async fn entries_are_stored_under_the_key_prefix_and_expire_five_minutes_after_the_route_ttl() {
    let t = Test::start(&[]).await;
    t.get("/max-age-5", "&ttl=100").await;
    let mut redis = redis::Client::open(format!("redis://{}", redis_address())).unwrap().get_multiplexed_async_connection().await.unwrap();
    let mut keys: Vec<String> = redis::cmd("KEYS").arg(format!("{}*", t.prefix)).query_async(&mut redis).await.unwrap();
    keys.sort();
    let digest = keys[0].strip_prefix(&t.prefix).unwrap().strip_suffix(":b").unwrap();
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)), "{digest}");
    assert_eq!(keys, [format!("{}{digest}:b", t.prefix), format!("{}{digest}:m", t.prefix)]);
    for key in keys {
        let ttl: i64 = redis::cmd("TTL").arg(key).query_async(&mut redis).await.unwrap();
        assert!((390..=400).contains(&ttl), "{ttl}");
    }
}

#[tokio::test]
async fn health_is_json() {
    let t = Test::start(&[]).await;
    assert_eq!(t.send(t.http.get(format!("{}/health", t.url))).await, reply("200", r#"{"status":"healthy"}"#));
}

#[tokio::test]
async fn redis_being_down_leaves_the_service_up_but_reports_unhealthy() {
    let t = Test::start(&[("ConnectionStrings__Redis", "127.0.0.1:1,abortConnect=false,connectTimeout=500,syncTimeout=500")]).await;
    assert_eq!(t.send(t.http.get(format!("{}/health", t.url))).await, reply("503", r#"{"status":"unhealthy"}"#));
}

#[tokio::test]
async fn redis_being_down_fails_startup_unless_abort_connect_is_false() {
    let mut settings = Settings::default();
    settings.set("ConnectionStrings__Redis", "127.0.0.1:1");
    let error = http_rediscache::start(Config::parse(&settings).unwrap()).await.err().unwrap();
    assert!(error.to_string().contains("Cannot connect to Redis"), "{error:#}");
}

#[tokio::test]
async fn stopping_ends_the_service() {
    let t = Test::start(&[]).await;
    t.service.stop.cancel();
    drop(t.http);
    tokio::time::timeout(Duration::from_secs(5), t.service.done).await.unwrap().unwrap();
}
