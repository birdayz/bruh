//! Explain a known site-side sign-in refusal.

pub(crate) const GOOGLE_NOTE: &str = concat!(
    "sign-in blocked by Google: this page says the browser or app may not be secure. ",
    "Google lists software-controlled browsers among the possible causes; the exact cause is not exposed here. ",
    "This is the site's decision, not a failed browser command or a wrong password, and retrying credentials will not change it. ",
    "Do not attempt to work around it: ask the user to complete this step themselves, ",
    "or use the service's supported OAuth/API integration. See https://support.google.com/accounts/answer/7675428"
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
