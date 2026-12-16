//! A runner's quote (R3.46, ADR 0120, d4): one signed `instruction.quote`
//! message, a JSON object of at most 4 KiB with bounded tokens, an amount
//! and a currency. The quote is the runner's word.

use std::fmt;

use serde_json::{Map, Value};

use super::{QUOTE_TIMEOUT, sign, signed_headers};
use crate::config::WebhookEntry;
use crate::outbound;

/// The most input or output tokens a quote may name.
const MAX_TOKENS: u64 = 1_000_000_000;

/// A runner's quote: tokens and, when given, an amount in a currency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Quote {
    /// Model input tokens.
    pub input_tokens: u64,
    /// Model output tokens.
    pub output_tokens: u64,
    /// An amount of money, as decimal text; empty when none.
    pub amount: String,
    /// Its currency, three upper-case ASCII letters; empty with no amount.
    pub currency: String,
}

/// The answer to one quote request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    /// The runner quoted.
    Quoted(Quote),
    /// The runner gave no quote, and why.
    NoQuote(Why),
}

/// Why a runner gave no quote, as the estimate's sentence ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// No answer within the quote timeout.
    Timeout,
    /// An answer whose status was not 2xx.
    Status(u16),
    /// The guard refused the URL.
    Refused(outbound::Refused),
    /// A 2xx answer that is not a quote.
    NotQuote,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::Timeout => write!(f, "no answer within {} s", QUOTE_TIMEOUT.as_secs()),
            Why::Status(status) => write!(f, "status {status}"),
            Why::Refused(refused) => write!(f, "the URL was refused ({})", refused.check()),
            Why::NotQuote => write!(f, "the answer is not a quote"),
        }
    }
}

/// Parses a runner's answer body as a quote; `None` for anything else.
pub(crate) fn parse(body: &[u8]) -> Option<Quote> {
    if body.is_empty() || body.len() > outbound::MAX_RESPONSE {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let input = token(object, "input_tokens")?;
    let output = token(object, "output_tokens")?;
    let amount = match object.get("amount") {
        None => None,
        Some(value) => {
            let text = value.as_str()?;
            if !valid_amount(text) {
                return None;
            }
            Some(text.to_owned())
        }
    };
    let currency = match object.get("currency") {
        None => None,
        Some(value) => {
            let text = value.as_str()?;
            if text.len() != 3 || !text.bytes().all(|byte| byte.is_ascii_uppercase()) {
                return None;
            }
            Some(text.to_owned())
        }
    };
    if amount.is_some() != currency.is_some() {
        return None;
    }
    let has_tokens = !matches!(input, Tokens::Absent) || !matches!(output, Tokens::Absent);
    if !has_tokens && amount.is_none() {
        return None;
    }
    Some(Quote {
        input_tokens: match input {
            Tokens::Absent => 0,
            Tokens::Count(count) => count,
        },
        output_tokens: match output {
            Tokens::Absent => 0,
            Tokens::Count(count) => count,
        },
        amount: amount.unwrap_or_default(),
        currency: currency.unwrap_or_default(),
    })
}

/// A token field: absent, or a JSON integer from 0 to [`MAX_TOKENS`].
enum Tokens {
    Absent,
    Count(u64),
}

fn token(object: &Map<String, Value>, key: &str) -> Option<Tokens> {
    match object.get(key) {
        None => Some(Tokens::Absent),
        Some(value) => {
            let count = value.as_u64()?;
            (count <= MAX_TOKENS).then_some(Tokens::Count(count))
        }
    }
}

/// `^[0-9]{1,9}(\.[0-9]{1,6})?$`.
fn valid_amount(text: &str) -> bool {
    let mut parts = text.split('.');
    let whole = parts.next().unwrap_or_default();
    if whole.is_empty() || whole.len() > 9 || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(fraction) => {
            !fraction.is_empty()
                && fraction.len() <= 6
                && fraction.bytes().all(|byte| byte.is_ascii_digit())
                && parts.next().is_none()
        }
    }
}

/// Sends one signed `instruction.quote` message with a fresh `webhook-id`
/// and waits at most [`QUOTE_TIMEOUT`] for the whole exchange, name
/// resolution included; `None` when no request could be made (a secret
/// file that cannot be read).
pub(super) async fn ask(
    entry: &WebhookEntry,
    transport: &outbound::Transport,
    body: &[u8],
    timestamp: i64,
) -> Option<Reply> {
    let secrets = match sign::read_secrets(&entry.secret_file) {
        Ok(secrets) => secrets,
        Err(error) => {
            tracing::warn!(
                endpoint = %entry.name,
                error = %error,
                "cannot read the webhook secret for a quote"
            );
            return None;
        }
    };
    let request = async {
        let target = match outbound::parse(
            &entry.url,
            &outbound::Policy::webhook(entry.allow_private),
            transport,
        )
        .await
        {
            Ok(target) => target,
            Err(refused) => return Reply::NoQuote(Why::Refused(refused)),
        };
        let id = sign::new_webhook_id();
        let headers = signed_headers(&secrets, &id, timestamp, body);
        match outbound::post(&target, &headers, body, transport, QUOTE_TIMEOUT).await {
            Ok(answer) if (200..=299).contains(&answer.status) => match parse(&answer.body) {
                Some(quote) => Reply::Quoted(quote),
                None => Reply::NoQuote(Why::NotQuote),
            },
            Ok(answer) => Reply::NoQuote(Why::Status(answer.status)),
            Err(_) => Reply::NoQuote(Why::Timeout),
        }
    };
    match tokio::time::timeout(QUOTE_TIMEOUT, request).await {
        Ok(reply) => Some(reply),
        Err(_) => Some(Reply::NoQuote(Why::Timeout)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bounds() {
        let quote = parse(
            br#"{"input_tokens":52000,"output_tokens":4000,"amount":"0.31","currency":"USD"}"#,
        )
        .unwrap();
        assert_eq!(
            quote,
            Quote {
                input_tokens: 52000,
                output_tokens: 4000,
                amount: "0.31".into(),
                currency: "USD".into(),
            }
        );
        // Unknown fields are ignored, and either part may stand alone.
        let tokens = parse(br#"{"input_tokens":0,"note":"ignored"}"#).unwrap();
        assert_eq!(
            tokens,
            Quote {
                input_tokens: 0,
                output_tokens: 0,
                amount: String::new(),
                currency: String::new(),
            }
        );
        let price = parse(br#"{"amount":"123456789.123456","currency":"EUR"}"#).unwrap();
        assert_eq!(price.amount, "123456789.123456");
        assert_eq!(price.currency, "EUR");
        assert_eq!(
            parse(br#"{"output_tokens":1000000000}"#)
                .unwrap()
                .output_tokens,
            1_000_000_000
        );
        for body in [
            &br#"{"input_tokens":1000000001}"#[..],
            br#"{"input_tokens":-1}"#,
            br#"{"input_tokens":1.5}"#,
            br#"{"input_tokens":1.0}"#,
            br#"{"amount":"1e3","currency":"USD"}"#,
            br#"{"amount":"0.1234567","currency":"USD"}"#,
            br#"{"amount":"1234567890","currency":"USD"}"#,
            br#"{"amount":"10"}"#,
            br#"{"amount":10,"currency":"USD"}"#,
            br#"{"amount":"10","currency":"usd"}"#,
            br#"{"amount":"10","currency":"US"}"#,
            br#"{"currency":"USD"}"#,
            br#"{"input_tokens":1,"currency":"USD"}"#,
            br"[]",
            br"{}",
            br#"{"input_tokens":1} trailing"#,
        ] {
            assert!(parse(body).is_none(), "{}", String::from_utf8_lossy(body));
        }
        // The body is bounded at 4 KiB.
        let mut at_limit = b"{\"input_tokens\":1,\"note\":\"".to_vec();
        let tail = b"\"}";
        at_limit.resize(4_096 - tail.len(), b'a');
        at_limit.extend_from_slice(tail);
        assert_eq!(at_limit.len(), 4_096);
        assert!(parse(&at_limit).is_some(), "exactly 4 KiB parses");
        let mut over = at_limit.clone();
        over.insert(over.len() - 2, b'a');
        assert_eq!(over.len(), 4_097);
        assert!(parse(&over).is_none(), "4,097 bytes is no quote");
    }

    #[test]
    fn the_reasons_are_the_estimate_s_wording() {
        assert_eq!(Why::Timeout.to_string(), "no answer within 5 s");
        assert_eq!(Why::Status(503).to_string(), "status 503");
        assert_eq!(
            Why::Refused(outbound::Refused::Private).to_string(),
            "the URL was refused (private)"
        );
        assert_eq!(Why::NotQuote.to_string(), "the answer is not a quote");
    }
}
