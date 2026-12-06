//! Language of the mails we send. The server stores only `en` or `id`; anything else reads
//! English.

/// `id` stays `id`; every other value, or none, is `en`.
pub fn pick(lang: Option<&str>) -> &'static str {
    if lang == Some("id") { "id" } else { "en" }
}

/// The message of a channel's test button.
pub fn alert_test(lang: &str) -> &'static str {
    if lang == "id" {
        "Pesan tes: notifikasi aktif."
    } else {
        "Test message: notifications are on."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_indonesian_is_not_english() {
        assert_eq!(pick(Some("id")), "id");
        for other in [Some("en"), Some("fr"), Some(""), Some("ID"), None] {
            assert_eq!(pick(other), "en");
        }
    }

    #[test]
    fn every_text_has_both_languages() {
        assert_ne!(alert_test("id"), alert_test("en"));
    }
}
