//! What a caller asks for: the upstream request to make, and the key its answer is cached under.
use std::collections::HashMap;

use axum::{
    body::Bytes,
    http::{
        HeaderMap, HeaderName, HeaderValue, Method,
        header::{self, CACHE_CONTROL, CONTENT_TYPE},
    },
};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use url::Url;

use crate::cache_control::CacheControl;

/// Never forwarded: hop-by-hop headers, those rebuilt from the buffered body, and `Accept-Encoding`, because the cache
/// negotiates its own so that it always stores plain content.
const NOT_FORWARDED: [HeaderName; 12] = [
    header::HOST,
    header::CONNECTION,
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("keep-alive"),
    header::TRANSFER_ENCODING,
    header::TE,
    header::TRAILER,
    header::UPGRADE,
    header::EXPECT,
    header::CONTENT_LENGTH,
    header::CONTENT_TYPE,
    header::ACCEPT_ENCODING,
];

/// Query parameters by name, in order. Names are case-insensitive.
type Query = Vec<(String, Vec<String>)>;

pub struct CacheRequest {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub key: String,
    /// The caller's `ttl`, in seconds.
    pub ttl: Option<u64>,
    /// GET, or a JSON object body: other bodies cannot be told apart by the key.
    pub cacheable: bool,
    /// The caller wants an answer from the upstream.
    pub skip_read: bool,
}

impl CacheRequest {
    pub fn parse(method: &Method, query: &str, headers: &HeaderMap, body: Bytes, key_prefix: &str) -> Result<Self, &'static str> {
        let query = parse_query(query);
        let url = values(&query, "url").join(",");
        if url.trim().is_empty() {
            return Err("missing 'url' query parameter");
        }
        let names = |parameter| values(&query, parameter).iter().filter(|v| !v.is_empty());
        let ttl = values(&query, "ttl").first().and_then(|t| t.trim().parse::<i32>().ok()).filter(|t| *t > 0);

        let mut url = Url::parse(&if url.contains("://") { url } else { format!("http://{url}") }).map_err(|_| "invalid 'url'")?;
        let mut upstream_query = parse_query(url.query().unwrap_or_default());
        url.set_query(None);
        url.set_fragment(None);
        let mut key = format!("{method} {url}");
        let reserved = |name: &str| matches!(name, "url" | "cacheVar" | "cacheHeader" | "ttl");
        upstream_query.extend(query.iter().filter(|(name, _)| !reserved(name)).cloned());
        let encoded = encode_query(&upstream_query);
        url.set_query(Some(&encoded).filter(|q| !q.is_empty()).map(String::as_str));

        let is_get = method == Method::GET;
        let fields = if is_get { None } else { json_fields(&body, headers) };
        let upstream_query = parse_query(&encoded);
        let vars = names("cacheVar").map(|name| {
            let in_query = upstream_query.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.join(","));
            (name, in_query.or_else(|| fields.as_ref()?.get(name).cloned()).unwrap_or_default())
        });
        add_to_key(&mut key, '|', vars.collect());
        let by_header = names("cacheHeader").map(|name| {
            let sent: Vec<_> = headers.get_all(name.as_str()).iter().map(|v| String::from_utf8_lossy(v.as_bytes())).collect();
            (name, sent.join(","))
        });
        add_to_key(&mut key, '#', by_header.collect());

        let mut forwarded = headers.clone();
        NOT_FORWARDED.iter().for_each(|name| {
            forwarded.remove(name);
        });
        if !is_get && body.is_empty() {
            forwarded.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0")); // the client leaves it out, and some servers insist
        } else if let Some(content_type) = headers.get(CONTENT_TYPE).filter(|_| !is_get) {
            forwarded.insert(CONTENT_TYPE, content_type.clone());
        }
        // Not credentials for the upstream, only part of the key.
        let _ = (url.set_username(""), url.set_password(None));
        let cache_control = CacheControl::of(headers.get_all(CACHE_CONTROL));
        Ok(Self {
            method: method.clone(),
            url,
            headers: forwarded,
            body: if is_get { Bytes::new() } else { body },
            key: Sha256::digest(key).iter().fold(key_prefix.to_owned(), |key, byte| key + &format!("{byte:02X}")),
            ttl: ttl.map(|t| t as u64),
            cacheable: is_get || fields.is_some(),
            skip_read: cache_control.no_cache || cache_control.no_store,
        })
    }
}

fn add_to_key(key: &mut String, separator: char, mut parts: Vec<(&String, String)>) {
    parts.sort_by_key(|(name, _)| *name); // stable, so a repeated name keeps its order
    for (name, value) in parts {
        key.push(separator);
        key.push_str(name);
        key.push('=');
        key.push_str(&value);
    }
}

fn values<'a>(query: &'a Query, name: &str) -> &'a [String] {
    query.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or(&[], |(_, values)| values)
}

fn parse_query(query: &str) -> Query {
    let mut parsed = Query::new();
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        let (name, value) = (decode(name), decode(value));
        match parsed.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            Some(known) => {
                known.0 = name;
                known.1.push(value);
            }
            None => parsed.push((name, vec![value])),
        }
    }
    parsed
}

/// Undoes `+` and percent encoding. What is not valid UTF-8 stays percent-encoded.
fn decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let [first, tail @ ..] = rest {
        let hex = |b: &u8| (*b as char).to_digit(16).map(|d| d as u8);
        let (byte, after) = match (first, tail) {
            (b'%', [high, low, after @ ..]) => match (hex(high), hex(low)) {
                (Some(high), Some(low)) => (high << 4 | low, after),
                _ => (b'%', tail),
            },
            (b'+', _) => (b' ', tail),
            _ => (*first, tail),
        };
        bytes.push(byte);
        rest = after;
    }
    let mut decoded = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        decoded.push_str(chunk.valid());
        chunk.invalid().iter().for_each(|b| push_encoded(&mut decoded, *b));
    }
    decoded
}

fn encode_query(query: &Query) -> String {
    let mut encoded = String::new();
    for (name, value) in query.iter().flat_map(|(name, values)| values.iter().map(move |v| (name, v))) {
        if !encoded.is_empty() {
            encoded.push('&');
        }
        encode(&mut encoded, name);
        encoded.push('=');
        encode(&mut encoded, value);
    }
    encoded
}

fn encode(to: &mut String, s: &str) {
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"!$()*,;@~-._".contains(&b) {
            to.push(b.into());
        } else {
            push_encoded(to, b);
        }
    }
}

fn push_encoded(to: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    to.extend(['%', HEX[usize::from(byte >> 4)].into(), HEX[usize::from(byte & 15)].into()]);
}

/// The top-level strings, numbers and booleans of a JSON object body. `None` for any other body: it is not cacheable.
fn json_fields(body: &[u8], headers: &HeaderMap) -> Option<HashMap<String, String>> {
    let content_type = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    if !content_type.to_ascii_lowercase().contains("json") {
        return None;
    }
    // Raw, because a number is keyed as it was written.
    let fields: HashMap<String, &RawValue> = serde_json::from_slice(body).ok()?;
    let mut scalars = HashMap::new();
    for (name, raw) in fields {
        let value = match raw.get() {
            "true" => "True".to_owned(), // as the .NET versions keyed it
            "false" => "False".to_owned(),
            text if text.starts_with('"') => serde_json::from_str(text).ok()?,
            text if text.starts_with(['{', '[', 'n']) => continue,
            number => number.to_owned(),
        };
        scalars.insert(name, value);
    }
    Some(scalars)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(method: Method, query: &str, headers: &[(&str, &str)], body: &str) -> CacheRequest {
        let headers = headers.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap())).collect::<HeaderMap>();
        CacheRequest::parse(&method, query, &headers, Bytes::from(body.to_owned()), "p:").unwrap_or_else(|e| panic!("{e}"))
    }

    fn key(query: &str) -> String {
        parse(Method::GET, query, &[], "").key
    }

    /// What the last .NET image, 0.1.27, did with every request in `checks/golden.py`: the same key and upstream request.
    #[test]
    fn requests_and_keys_are_those_of_the_dotnet_version() {
        let golden: serde_json::Value = serde_json::from_str(include_str!("../golden/requests.json")).unwrap();
        let mut compared = 0;
        for entry in golden.as_array().unwrap() {
            let (case, text) = (&entry["case"], |v: &serde_json::Value| v.as_str().unwrap().to_owned());
            let Some(upstream) = entry["upstream"].get(0) else { continue };
            let headers: Vec<_> = case["headers"].as_object().unwrap().iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect();
            let (_, query) = case["target"].as_str().unwrap().split_once('?').unwrap();
            let request = parse(text(&case["method"]).parse().unwrap(), query, &headers, &text(&case["body"]));

            let target = &request.url[url::Position::BeforePath..];
            assert_eq!((target, request.body.as_ref()), (&*text(&upstream["target"]), text(&upstream["body"]).as_bytes()), "{case}");
            if let Some(stored) = entry["redis"].get(0) {
                assert_eq!(request.key.replace("p:", "plat-cache:") + ":b", text(&stored[0]), "{case}");
                assert!(request.cacheable, "{case}");
                compared += 1;
            }
        }
        assert!(compared > 40, "{compared}");
    }

    #[test]
    fn build_key_is_stable_and_ignores_cachevar_order() {
        assert_eq!(key("url=h/p&cacheVar=a&cacheVar=b&a=1&b=2"), key("url=h/p&b=2&a=1&cacheVar=b&cacheVar=a"));
    }

    #[test]
    fn build_key_changes_when_a_var_value_or_the_path_changes() {
        assert_ne!(key("url=h/p&cacheVar=a&a=1"), key("url=h/p&cacheVar=a&a=2"));
        assert_ne!(key("url=h/a"), key("url=h/b"));
    }

    #[test]
    fn build_key_starts_with_the_prefix_and_ends_in_a_sha256_hex_digest() {
        // printf 'GET http://svc/x|a=1#h=2' | sha256sum
        let request = parse(Method::GET, "url=svc/x&a=1&cacheVar=a&cacheHeader=h", &[("h", "2")], "");
        assert_eq!(request.key, "p:1E83DA14B7573B177E6F0D900485B9FCDA6469285AB31B7AADFA54BDB42729E1");
    }

    #[test]
    fn a_missing_or_invalid_url_is_refused() {
        for query in ["", "url=", "url=%20", "url=http://", "url=http://a:b:c/"] {
            assert!(CacheRequest::parse(&Method::GET, query, &HeaderMap::new(), Bytes::new(), "p:").is_err(), "{query}");
        }
    }

    #[test]
    fn client_wants_fresh_reads_cache_control() {
        for (value, expected) in [("no-cache", true), ("no-store", true), ("max-age=600", false)] {
            assert_eq!(parse(Method::GET, "url=h", &[("cache-control", value)], "").skip_read, expected, "{value}");
        }
        assert!(!parse(Method::GET, "url=h", &[], "").skip_read);
    }

    #[test]
    fn credentials_in_the_url_split_the_cache_but_are_not_sent() {
        let request = parse(Method::GET, "url=http://u:p@h/x", &[], "");
        assert_eq!(request.url.as_str(), "http://h/x");
        assert_ne!(request.key, key("url=http://h/x"));
    }

    fn fields(body: &str, content_type: &str) -> Option<HashMap<String, String>> {
        json_fields(body.as_bytes(), &HeaderMap::from_iter([(CONTENT_TYPE, content_type.parse().unwrap())]))
    }

    #[test]
    fn parse_body_extracts_top_level_scalars_only() {
        let fields = fields(r#"{"brand":"x","page":3,"open":true,"nested":{"a":1},"none":null}"#, "application/json").unwrap();
        let expected = [("brand", "x"), ("page", "3"), ("open", "True")].map(|(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!(fields, HashMap::from(expected));
    }

    #[test]
    fn parse_body_returns_none_when_the_body_is_not_a_usable_json_object() {
        for (body, content_type) in
            [("plain", "text/plain"), ("", "application/json"), ("[1,2,3]", "application/json"), ("{not-json", "application/json")]
        {
            assert_eq!(fields(body, content_type), None, "{body}");
        }
        assert_eq!(json_fields(br#"{"a":1}"#, &HeaderMap::new()), None, "no content type");
    }

    #[test]
    fn invalid_utf8_stays_percent_encoded() {
        assert_eq!(decode("a%FFb%c3%a9+%"), "a%FFbé %");
    }
}
