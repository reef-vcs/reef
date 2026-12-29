//! AWS Signature Version 4 over `ring`.

use std::fmt::Write as _;
use std::time::SystemTime;

use hyper::Request;
use hyper::header::{AUTHORIZATION, HeaderName, HeaderValue};
use jiff::Timestamp;
use ring::{digest, hmac};
use zeroize::Zeroizing;

/// An access key pair. The secret is wiped when dropped.
pub(super) struct Credentials {
    pub(super) access_key_id: String,
    pub(super) secret_access_key: Zeroizing<String>,
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

/// Percent-encodes everything but the unreserved characters, and `/` too
/// unless `keep_slash`, as S3 canonicalizes a path or a query.
pub(super) fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (keep_slash && byte == b'/')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn mac(key: &[u8], data: &str) -> hmac::Tag {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
}

/// Adds `x-amz-date` and `Authorization` to `request`, signing every header it
/// carries. The path and query must already be percent-encoded as
/// [`encode`] does, and `payload_sha256` is the body's digest in hex.
pub(super) fn sign<T>(
    request: &mut Request<T>,
    payload_sha256: &str,
    credentials: &Credentials,
    region: &str,
    service: &str,
    at: SystemTime,
) -> Result<(), String> {
    let at = Timestamp::try_from(at).map_err(|error| error.to_string())?;
    let time = at.strftime("%Y%m%dT%H%M%SZ").to_string();
    let date = at.strftime("%Y%m%d").to_string();
    request.headers_mut().insert(
        HeaderName::from_static("x-amz-date"),
        HeaderValue::from_str(&time).map_err(|error| error.to_string())?,
    );

    let mut names: Vec<&str> = request.headers().keys().map(HeaderName::as_str).collect();
    names.sort_unstable();
    let mut headers = String::new();
    for name in &names {
        let values = request
            .headers()
            .get_all(*name)
            .iter()
            .map(|value| {
                let value = value.to_str().map_err(|error| error.to_string())?;
                Ok(value.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let _ = writeln!(headers, "{name}:{}", values.join(","));
    }
    let signed = names.join(";");

    let mut query: Vec<(&str, &str)> = request
        .uri()
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .collect();
    query.sort_unstable();
    let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();

    let canonical = format!(
        "{}\n{}\n{}\n{headers}\n{signed}\n{payload_sha256}",
        request.method(),
        request.uri().path(),
        query.join("&"),
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );

    let secret = Zeroizing::new(format!("AWS4{}", *credentials.secret_access_key));
    let key = mac(secret.as_bytes(), &date);
    let key = mac(key.as_ref(), region);
    let key = mac(key.as_ref(), service);
    let key = mac(key.as_ref(), "aws4_request");
    let signature = hex(mac(key.as_ref(), &to_sign).as_ref());

    let mut authorization = HeaderValue::from_str(&format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        credentials.access_key_id
    ))
    .map_err(|error| error.to_string())?;
    authorization.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, authorization);
    Ok(())
}

#[cfg(test)]
mod tests {
    use hyper::Method;

    use super::*;

    /// One case of the AWS `SigV4` test suite (`awslabs/aws-c-auth`,
    /// `tests/aws-signing-test-suite/v4`), all for the same key, region,
    /// service and instant.
    fn signature(method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "example.amazonaws.com");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(()).unwrap();
        let credentials = Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: Zeroizing::new(
                "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            ),
        };
        sign(
            &mut request,
            &sha256_hex(body.as_bytes()),
            &credentials,
            "us-east-1",
            "service",
            "2015-08-30T12:36:00Z".parse::<Timestamp>().unwrap().into(),
        )
        .unwrap();
        let authorization = &request.headers()[AUTHORIZATION];
        let text = std::str::from_utf8(authorization.as_bytes()).unwrap();
        assert!(text.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, "
        ));
        text.split_once("Signature=").unwrap().1.to_owned()
    }

    #[test]
    fn matches_the_aws_test_suite_vectors() {
        // get-vanilla
        assert_eq!(
            signature(Method::GET, "/", &[], ""),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        // get-vanilla-query-order-key-case
        assert_eq!(
            signature(Method::GET, "/?Param2=value2&Param1=value1", &[], ""),
            "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
        );
        // get-header-value-trim
        assert_eq!(
            signature(
                Method::GET,
                "/",
                &[("my-header1", " value1"), ("my-header2", " \"a   b   c\"")],
                ""
            ),
            "acc3ed3afb60bb290fc8d2dd0098b9911fcaa05412b367055dee359757a9c736"
        );
        // post-x-www-form-urlencoded
        assert_eq!(
            signature(
                Method::POST,
                "/",
                &[
                    ("content-type", "application/x-www-form-urlencoded"),
                    ("content-length", "13"),
                    (
                        "x-amz-content-sha256",
                        "9095672bbd1f56dfc5b65f3e153adc8731a4a654192329106275f4c7b24d0b6e"
                    ),
                ],
                "Param1=value1"
            ),
            "d3875051da38690788ef43de4db0d8f280229d82040bfac253562e56c3f20e0b"
        );
    }

    #[test]
    fn encodes_as_s3_canonicalizes() {
        assert_eq!(encode("a b+c/~é", true), "a%20b%2Bc/~%C3%A9");
        assert_eq!(encode("a/b=c&d", false), "a%2Fb%3Dc%26d");
    }
}
