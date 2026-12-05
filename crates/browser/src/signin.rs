//! Explain a known site-side sign-in refusal without trying to evade it.

pub(crate) const GOOGLE_NOTE: &str = concat!(
    "sign-in blocked by Google: this page says the browser or app may not be secure. ",
    "Google lists software-controlled browsers among the possible causes; the exact cause is not exposed here. ",
    "Headful mode still uses WebDriver BiDi; making this window visible does not make it an ordinary browser. ",
    "For a local Firefox browser: sign in in ordinary Firefox, select its profile once with ",
    "`:browser-profile`, then close/reopen the browser tool for a fresh snapshot. Selection authorizes ",
    "copies of that source's current cookies, saved logins and localStorage across sites on every launch, ",
    "not just Google; already-open browsers are unchanged. ",
    "The local command does not transfer credentials to a remote computer. ",
    "The site may still require reauthentication or refuse automation; use its supported OAuth/API integration instead. ",
    "Retrying credentials here is not a fix. See https://support.google.com/accounts/answer/7675428"
);

/// Match the actual origin and rejection path, not a query, title or lookalike.
pub(crate) fn google_rejection(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://accounts.google.com/") else {
        return false;
    };
    matches!(
        rest.split(['?', '#']).next(),
        Some("v3/signin/rejected" | "signin/rejected")
    )
}

pub(crate) fn unsupported_browser(text: &str) -> bool {
    // A line wrap in the rendered message must not hide the diagnostic.
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    normalized.contains("This browser or app may not be secure")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_google_https_rejection_endpoint_matches() {
        for url in [
            "https://accounts.google.com/v3/signin/rejected",
            "https://accounts.google.com/v3/signin/rejected?service=mail#help",
            "https://accounts.google.com/signin/rejected?continue=https://mail.google.com/",
        ] {
            assert!(google_rejection(url), "{url}");
        }
        for url in [
            "http://accounts.google.com/v3/signin/rejected",
            "https://accounts.google.com.example.org/v3/signin/rejected",
            "https://accounts.google.com@example.org/v3/signin/rejected",
            "https://example.org/?next=https://accounts.google.com/v3/signin/rejected",
            "https://accounts.google.com/v3/signin/identifier",
            "https://accounts.google.com/v3/signin/rejected-other",
        ] {
            assert!(!google_rejection(url), "{url}");
        }
    }

    #[test]
    fn distinguishes_the_browser_message_from_other_rejections() {
        assert!(unsupported_browser(
            "Couldn't sign you in\nThis browser or app may not be secure. Learn more"
        ));
        assert!(unsupported_browser(
            "This browser or app\nmay not be secure."
        ));
        for text in ["", "Wrong password. Try again.", "Couldn't sign you in"] {
            assert!(!unsupported_browser(text));
        }
    }
}
