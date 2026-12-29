//! The token goes only to the URL and pin it was given for, over a verified
//! connection, and into no error.

use std::error::Error as _;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use reef_api::store::v1;
use reef_client::remote::Token;
use reef_store_core::errors::{conflict, exhausted, ref_moved, unavailable_cause};
use reef_store_core::names::RefKey;
use reef_sync::{Credential, Store, SyncError};
use tonic::{Code, Status};

use crate::fake::{Fake, Script, fail, ok, store_info};
use crate::positions::open_with;
use crate::support::{TOKEN, commit, credential, remote, ticker};

fn untouched(fake: &Fake) {
    assert_eq!(fake.seen.connections.load(Ordering::SeqCst), 0);
    assert!(
        fake.seen
            .tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_wrong_pin_sends_no_token() {
    ticker();
    let fake = Fake::start(Script::default()).await;
    let remote = remote(&fake.url, &format!("sha256:{}", "0".repeat(64)));
    let error = Store::connect(&remote, &credential(&remote))
        .await
        .expect_err("not the pinned key");
    assert!(
        matches!(&error, SyncError::Tls { reason, .. }
            if reason.starts_with("the store presented")),
        "{error:?}"
    );
    assert!(!error.to_string().contains("daemon"), "{error}");
    assert!(
        fake.seen
            .tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn a_changed_url_sends_no_token() {
    ticker();
    let given_for = Fake::start(Script::default()).await;
    let changed_to = Fake::start(Script::default()).await;
    let credential = credential(&remote(&given_for.url, &given_for.pin));
    // The other store's own pin, as a remote rewritten whole would have.
    let error = Store::connect(&remote(&changed_to.url, &changed_to.pin), &credential)
        .await
        .expect_err("another URL");
    assert!(
        matches!(error, SyncError::TokenNotForStore { .. }),
        "{error:?}"
    );
    untouched(&changed_to);
}

#[tokio::test(start_paused = true)]
async fn a_changed_pin_sends_no_token() {
    ticker();
    let fake = Fake::start(Script::default()).await;
    let mut unpinned = remote(&fake.url, &fake.pin);
    let credential = credential(&unpinned);
    unpinned.pin = None;
    let error = Store::connect(&unpinned, &credential)
        .await
        .expect_err("another pin");
    assert!(
        matches!(error, SyncError::TokenNotForStore { .. }),
        "{error:?}"
    );
    untouched(&fake);
}

/// Everything an error shows, its sources included.
fn shown(error: &SyncError) -> String {
    let mut text = format!("{error} {error:?}");
    let mut source = error.source();
    while let Some(cause) = source {
        let _ = write!(text, " {cause} {cause:?}");
        source = cause.source();
    }
    text
}

/// A store that puts the token in every string it can, once cut in two by a
/// control character.
fn echo() -> String {
    let (first, second) = TOKEN.split_at(20);
    format!("{TOKEN} {first}\u{1}{second}\u{202e}")
}

#[tokio::test(start_paused = true)]
async fn errors_never_hold_the_token() {
    ticker();
    let statuses: [fn() -> Status; 6] = [
        || Status::internal(echo()),
        || conflict(&echo(), echo(), [(echo(), echo())].into()),
        || unavailable_cause(&echo(), 0),
        || exhausted(&format!("unanchored_{}", echo()), 0),
        || ref_moved(&[(RefKey::Bookmark(echo()), echo())]),
        || {
            reef_store_core::errors::failure(
                Code::Unauthenticated,
                reef_api::v1::ErrorKind::PermissionDenied,
                reef_api::error::STORE_TOKEN_INVALID,
                echo(),
                [("state".to_owned(), echo())].into(),
            )
        },
    ];
    let mut scripts: Vec<Script> = statuses
        .into_iter()
        .map(|status| Script {
            check_objects: Box::new(move |_| fail(status())),
            ..Script::default()
        })
        .collect();
    scripts.push(Script {
        store_info: Box::new(move |_| fail(Status::internal(echo()))),
        ..Script::default()
    });
    for script in scripts {
        let fake = Fake::start(script).await;
        let remote = remote(&fake.url, &fake.pin);
        let error = match Store::connect(&remote, &credential(&remote)).await {
            Err(error) => error,
            Ok(_) => open_with(&fake, Arc::default())
                .await
                .check_objects(&[commit(1).0])
                .await
                .expect_err("refused"),
        };
        let text = shown(&error);
        assert!(!text.contains("secret"), "{text}");
        assert!(
            !text.contains('\u{202e}') && !text.contains('\u{1}'),
            "{text}"
        );
        assert!(text.len() < 8_000, "{}", text.len());
    }
}

#[tokio::test(start_paused = true)]
async fn what_the_store_reports_of_itself_is_cleaned_and_cut() {
    ticker();
    let fake = Fake::start(Script {
        store_info: Box::new(|_| {
            ok(v1::GetStoreInfoResponse {
                version: format!("1.0\u{1b}[31m {}{}", echo(), "x".repeat(10_000)),
                ..store_info()
            })
        }),
        ..Script::default()
    })
    .await;
    let remote = remote(&fake.url, &fake.pin);
    let store = Store::connect(&remote, &credential(&remote))
        .await
        .expect("connected");
    let version = &store.info().version;
    assert!(version.starts_with("1.0[31m [token] [token]"), "{version}");
    assert_eq!(version.len(), 500);
    assert!(!format!("{store:?}").contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn a_token_that_cannot_be_sent_is_refused_before_connecting() {
    ticker();
    let fake = Fake::start(Script::default()).await;
    let remote = remote(&fake.url, &fake.pin);
    for token in ["", "line\nbreak"] {
        let credential = Credential {
            remote: remote.clone(),
            token: Token::new(token),
        };
        let error = Store::connect(&remote, &credential)
            .await
            .expect_err("unusable");
        assert!(matches!(error, SyncError::InvalidToken), "{error:?}");
    }
    untouched(&fake);
}
