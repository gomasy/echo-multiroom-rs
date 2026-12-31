//! Resolving a client-advertised language code (X-App-Lang, Alexa's
//! request.locale) to a locale we ship.

/// The i18n! macro's own fallback, so the two cannot disagree.
pub fn fallback() -> &'static str {
    crate::_RUST_I18N_FALLBACK_LOCALE
        .and_then(|l| l.first())
        .copied()
        .unwrap_or_else(|| crate::die("i18n fallback locale is not set"))
}

pub fn or_default(code: Option<&str>) -> String {
    code.and_then(resolve)
        .unwrap_or_else(|| fallback().to_string())
}

fn resolve(code: &str) -> Option<String> {
    let code = code.trim().to_ascii_lowercase();
    if code.is_empty() {
        return None;
    }
    let available = rust_i18n::available_locales!();
    if available.iter().any(|a| a.as_ref() == code) {
        return Some(code);
    }
    let base = code.split('-').next()?;
    if available.iter().any(|a| a.as_ref() == base) {
        return Some(base.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_a_language_code_to_a_shipped_locale() {
        assert_eq!(resolve("ja"), Some("ja".to_string()));
        assert_eq!(resolve("en-US"), Some("en".to_string()));
        assert_eq!(resolve("xx-YY"), None);
        assert_eq!(resolve("   "), None);
        assert_eq!(or_default(Some("xx")), fallback());
        assert_eq!(or_default(None), "en");
    }
}
