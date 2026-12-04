//! Search engines for the omnibox (UI-022).
//!
//! Built-in providers plus a custom URL template (`https:` only, with
//! `%s` for the query). Until the user picks one (first-run choice screen
//! or settings), DuckDuckGo is used. Remote suggestions are off: nothing
//! is sent to the provider until the user submits a search (PRIV-004).

/// A built-in search provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    /// Stable id stored in the preferences and accepted by `--search-engine`.
    pub id: &'static str,
    /// Display name.
    pub name: &'static str,
    /// URL template (`%s` is the URL-encoded query).
    pub template: &'static str,
}

/// The built-in providers, in alphabetical order (the choice screen shows
/// them in a neutral, shuffled order).
pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "bing",
        name: "Bing",
        template: "https://www.bing.com/search?q=%s",
    },
    Provider {
        id: "brave",
        name: "Brave Search",
        template: "https://search.brave.com/search?q=%s",
    },
    Provider {
        id: "duckduckgo",
        name: "DuckDuckGo",
        template: "https://duckduckgo.com/?q=%s",
    },
    Provider {
        id: "ecosia",
        name: "Ecosia",
        template: "https://www.ecosia.org/search?q=%s",
    },
    Provider {
        id: "google",
        name: "Google",
        template: "https://www.google.com/search?q=%s",
    },
    Provider {
        id: "startpage",
        name: "Startpage",
        template: "https://www.startpage.com/do/search?q=%s",
    },
];

/// The provider used until the user chooses.
pub const DEFAULT_PROVIDER: &str = "duckduckgo";

/// Id of a custom template in the preferences.
pub const CUSTOM: &str = "custom";

/// The built-in provider with `id` (case-insensitive; also accepts the
/// display name without spaces, e.g. `bravesearch`).
pub fn provider(id: &str) -> Option<&'static Provider> {
    let id = id.trim().to_ascii_lowercase();
    PROVIDERS
        .iter()
        .find(|p| p.id == id || p.name.to_ascii_lowercase().replace(' ', "") == id.replace(' ', ""))
}

/// Checks a custom search template: an `https:` URL containing `%s`.
/// Returns the trimmed template.
pub fn validate_custom(template: &str) -> Result<String, String> {
    let t = template.trim();
    if t.len() > 2048 {
        return Err("The address is too long.".into());
    }
    if !t.contains("%s") {
        return Err("The address must contain %s where the search terms go.".into());
    }
    let sample = t.replace("%s", "test");
    match rustomium_url::Url::parse(&sample) {
        Ok(u) if u.scheme() == "https" && !u.hostname().is_empty() => Ok(t.to_owned()),
        Ok(_) => Err("Only https:// addresses can be used.".into()),
        Err(_) => Err("This is not a valid address.".into()),
    }
}

/// The template for a stored choice (`None`: not chosen yet).
pub fn template_for(choice: Option<&str>, custom: Option<&str>) -> String {
    match choice {
        Some(CUSTOM) => custom
            .and_then(|c| validate_custom(c).ok())
            .unwrap_or_else(|| default_template().to_owned()),
        Some(id) => {
            provider(id).map_or_else(|| default_template().to_owned(), |p| p.template.to_owned())
        }
        None => default_template().to_owned(),
    }
}

/// The name of the built-in provider using `template` (the omnibox's
/// "Search with …" row); `None` for a custom template.
pub fn name_for_template(template: &str) -> Option<&'static str> {
    PROVIDERS
        .iter()
        .find(|p| p.template == template)
        .map(|p| p.name)
}

/// The default provider's template.
pub fn default_template() -> &'static str {
    provider(DEFAULT_PROVIDER).map_or("https://duckduckgo.com/?q=%s", |p| p.template)
}

/// The providers in a neutral order for the choice screen: rotated by
/// `seed` so that no provider is always first.
pub fn neutral_order(seed: u64) -> Vec<&'static Provider> {
    let n = PROVIDERS.len();
    let start = (seed % n as u64) as usize;
    (0..n).map(|i| &PROVIDERS[(start + i) % n]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_and_templates() {
        assert_eq!(
            provider("Google").unwrap().template,
            "https://www.google.com/search?q=%s"
        );
        assert_eq!(provider("brave").unwrap().name, "Brave Search");
        assert_eq!(
            name_for_template("https://duckduckgo.com/?q=%s"),
            Some("DuckDuckGo")
        );
        assert_eq!(name_for_template("https://x.example/?q=%s"), None);
        assert_eq!(provider("Brave Search").unwrap().id, "brave");
        assert!(provider("altavista").is_none());
        assert_eq!(template_for(None, None), "https://duckduckgo.com/?q=%s");
        assert_eq!(
            template_for(Some("bing"), None),
            "https://www.bing.com/search?q=%s"
        );
        assert_eq!(
            template_for(Some(CUSTOM), Some("https://s.example/?q=%s")),
            "https://s.example/?q=%s"
        );
        // A bad custom template falls back to the default.
        assert_eq!(
            template_for(Some(CUSTOM), Some("http://x/?q=%s")),
            default_template()
        );
        for p in PROVIDERS {
            assert!(validate_custom(p.template).is_ok(), "{}", p.id);
        }
    }

    #[test]
    fn custom_template_validation() {
        assert!(validate_custom("https://search.example/?q=%s").is_ok());
        assert!(validate_custom("  https://search.example/find/%s  ").is_ok());
        assert!(validate_custom("http://search.example/?q=%s").is_err());
        assert!(validate_custom("https://search.example/?q=").is_err());
        assert!(validate_custom("javascript:alert(%s)").is_err());
        assert!(validate_custom("not a url %s").is_err());
        assert!(validate_custom("file:///etc/%s").is_err());
    }

    #[test]
    fn neutral_order_rotates() {
        let a: Vec<_> = neutral_order(0).iter().map(|p| p.id).collect();
        let b: Vec<_> = neutral_order(1).iter().map(|p| p.id).collect();
        assert_ne!(a[0], b[0]);
        assert_eq!(a.len(), PROVIDERS.len());
    }
}
