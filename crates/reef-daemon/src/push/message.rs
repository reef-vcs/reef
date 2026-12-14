//! The one JSON a push carries (R3.40, ADR 0119), for iOS's declarative
//! notifications and for a service worker that shows it: `web_push: 8030`
//! and a `notification` whose words are the daemon's headline and the
//! repository's name, never an agent's text (S-421). The plaintext is
//! padded and encrypted by [`super::crypto`].

use serde_json::json;

use super::PushError;
use super::crypto::{self, Body, Keys};

/// The words a message shows and the page it opens.
#[derive(Clone, Debug)]
pub(crate) struct Notification {
    /// The title, the daemon's headline.
    pub title: String,
    /// The body, the repository's name or "Reef".
    pub body: String,
    /// The same-origin page a tap opens.
    pub navigate: String,
}

/// The message's JSON, before encryption.
#[expect(clippy::expect_used, reason = "a JSON object of strings serializes")]
pub(crate) fn json(notification: &Notification) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "web_push": 8030,
        "notification": {
            "title": notification.title,
            "body": notification.body,
            "navigate": notification.navigate,
            "lang": "en",
            "silent": false,
        }
    }))
    .expect("a JSON object of strings")
}

/// The message's encrypted body.
pub(crate) fn encrypt(keys: &Keys<'_>, notification: &Notification) -> Result<Body, PushError> {
    crypto::encrypt(keys, &json(notification))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn the_json_is_the_declarative_message() {
        let bytes = json(&Notification {
            title: "Needs a sign-off from owners".to_owned(),
            body: "reef".to_owned(),
            navigate: "https://mac.example:7470/repos/a3dda866/items/proposal:abc".to_owned(),
        });
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["web_push"], 8030);
        assert_eq!(
            value["notification"]["title"],
            "Needs a sign-off from owners"
        );
        assert_eq!(value["notification"]["body"], "reef");
        assert_eq!(
            value["notification"]["navigate"],
            "https://mac.example:7470/repos/a3dda866/items/proposal:abc"
        );
        assert_eq!(value["notification"]["lang"], "en");
        assert_eq!(value["notification"]["silent"], false);
    }
}
