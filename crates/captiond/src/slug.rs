//! Channel name slugs.
//!
//! A slug is the lowercase name with every run of non-alphanumeric characters
//! collapsed to a single `-`, so `BBC One HD` and `bbc  one-hd` both resolve to
//! `bbc-one-hd`. Matching is case-insensitive; the first channel in the
//! Dispatcharr list wins when two names collide.

/// Turns a channel name into its slug.
pub fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut separator = false;
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else {
            separator = true;
        }
    }
    out
}

/// Whether `query` addresses a channel with this id and name.
pub fn matches(query: &str, id: u32, name: &str) -> bool {
    if query == id.to_string() {
        return true;
    }
    let query_slug = slugify(query);
    !query_slug.is_empty() && query_slug == slugify(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_collapse_punctuation_and_case() {
        assert_eq!(slugify("BBC One HD"), "bbc-one-hd");
        assert_eq!(slugify("  BBC   One -- HD  "), "bbc-one-hd");
        assert_eq!(slugify("Sky Sports F1®"), "sky-sports-f1");
        assert_eq!(slugify("Café TV"), "café-tv");
        assert_eq!(slugify("24/7 News"), "24-7-news");
        assert_eq!(slugify("!!!"), "");
    }

    #[test]
    fn matching_accepts_id_or_slug() {
        assert!(matches("12", 12, "BBC One HD"));
        assert!(matches("bbc one hd", 12, "BBC One HD"));
        assert!(matches("BBC-ONE-HD", 12, "BBC One HD"));
        assert!(!matches("13", 12, "BBC One HD"));
        assert!(!matches("bbc-one", 12, "BBC One HD"));
        assert!(!matches("", 12, "BBC One HD"));
    }
}
