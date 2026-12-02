//! Case-insensitive name matching shared by searches and sibling-name checks.

/// `s` with case removed, for comparing and searching names case-insensitively as
/// Windows clients do.
///
/// Folds each character on its own to its Unicode lowercase form, and the final sigma
/// `ς` to `σ`, so the fold of a path is the folded names joined by `/`. The database
/// stores names folded with this; SQL `LOWER` is not used, as SQLite folds only ASCII
/// and PostgreSQL folds by the database locale.
#[must_use]
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_unicode_case() {
        assert_eq!(fold("Été ÜBER Straße"), "été über straße");
        assert_eq!(fold("ΟΔΟΣ"), fold("οδος"));
        assert_eq!(fold("İ"), "i\u{307}");
    }

    #[test]
    fn a_path_folds_name_by_name() {
        let names = ["Show ΣΑΣ", "Season É", "ΣΑΣ.mkv"];
        let folded: Vec<String> = names.iter().map(|n| fold(n)).collect();
        assert_eq!(fold(&names.join("/")), folded.join("/"));
    }
}
