//! The persisted `lang` hint of the read card: port of
//! `readLangHintForPath` from `@deepseek-ai/dsh-util-code-language`. The
//! table is pinned verbatim — recorded sessions hold these exact values.

/// Extension → persisted hint, mirroring `LANGUAGES` flattened through
/// `READ_LANG_BY_EXTENSION` over `SHORT_BY_LANGUAGE`. Entries whose canonical
/// id the short-name table spells differently appear with the persisted short
/// value; `tsx`/`jsx`/`tf`/`tfvars`/`gradle` keep their suffix.
const READ_LANG_BY_EXTENSION: &[(&str, &str)] = &[
    ("ts", "ts"),
    ("tsx", "tsx"),
    ("mts", "ts"),
    ("cts", "ts"),
    ("js", "js"),
    ("jsx", "jsx"),
    ("mjs", "js"),
    ("cjs", "js"),
    ("sh", "sh"),
    ("bash", "sh"),
    ("zsh", "sh"),
    ("fish", "fish"),
    ("json", "json"),
    ("jsonc", "json"),
    ("jsonl", "json"),
    ("ndjson", "json"),
    ("ipynb", "json"),
    ("csv", "csv"),
    ("py", "py"),
    ("pyw", "py"),
    ("pyi", "py"),
    ("rb", "rb"),
    ("rake", "rb"),
    ("gemspec", "rb"),
    ("go", "go"),
    ("rs", "rs"),
    ("java", "java"),
    ("c", "c"),
    ("h", "c"),
    ("cc", "cpp"),
    ("cpp", "cpp"),
    ("cxx", "cpp"),
    ("hh", "cpp"),
    ("hpp", "cpp"),
    ("hxx", "cpp"),
    ("cs", "cs"),
    ("kt", "kotlin"),
    ("kts", "kotlin"),
    ("swift", "swift"),
    ("php", "php"),
    ("yaml", "yaml"),
    ("yml", "yaml"),
    ("toml", "toml"),
    ("ini", "ini"),
    ("conf", "ini"),
    ("cfg", "ini"),
    ("properties", "ini"),
    ("env", "env"),
    ("log", "log"),
    ("diff", "diff"),
    ("patch", "diff"),
    ("http", "http"),
    ("md", "md"),
    ("markdown", "md"),
    ("mdx", "mdx"),
    ("rst", "rst"),
    ("tex", "tex"),
    ("sty", "tex"),
    ("cls", "tex"),
    ("bib", "bib"),
    ("adoc", "adoc"),
    ("html", "html"),
    ("htm", "html"),
    ("xhtml", "html"),
    ("css", "css"),
    ("scss", "scss"),
    ("less", "less"),
    ("sql", "sql"),
    ("xml", "xml"),
    ("xsd", "xml"),
    ("xsl", "xml"),
    ("xslt", "xml"),
    ("plist", "xml"),
    ("svg", "xml"),
    ("lua", "lua"),
    ("bat", "bat"),
    ("cmd", "bat"),
    ("ps1", "ps1"),
    ("psm1", "ps1"),
    ("psd1", "ps1"),
    ("r", "r"),
    ("jl", "jl"),
    ("dart", "dart"),
    ("scala", "scala"),
    ("clj", "clj"),
    ("cljs", "clj"),
    ("edn", "clj"),
    ("erl", "erl"),
    ("hrl", "erl"),
    ("ex", "ex"),
    ("exs", "ex"),
    ("hs", "hs"),
    ("fs", "fs"),
    ("fsi", "fs"),
    ("fsx", "fs"),
    ("vb", "vb"),
    ("pl", "pl"),
    ("pm", "pl"),
    ("v", "v"),
    ("sv", "sv"),
    ("svh", "sv"),
    ("graphql", "graphql"),
    ("gql", "graphql"),
    ("proto", "proto"),
    ("tf", "tf"),
    ("tfvars", "tfvars"),
    ("hcl", "tf"),
    ("nix", "nix"),
    ("vue", "vue"),
    ("svelte", "svelte"),
    ("makefile", "make"),
    ("mk", "make"),
    ("cmake", "cmake"),
    ("gradle", "gradle"),
    ("groovy", "groovy"),
];

/// The extension of the final path segment (both separators recognized; a
/// leading dot is the separator, so `.env` resolves to `env` while
/// `.gitignore` has no extension).
fn extension_for_path(path: &str) -> Option<String> {
    let slash = path.rfind(['/', '\\']);
    let base = &path[slash.map_or(0, |index| index + 1)..];
    let dot = base.rfind('.')?;
    Some(base[dot + 1..].to_lowercase())
}

/// The persisted language hint of a read path, or `None` for an unrecognized
/// suffix (`readLangHintForPath`).
pub fn lang_hint_for_path(path: &str) -> Option<&'static str> {
    let extension = extension_for_path(path)?;
    READ_LANG_BY_EXTENSION
        .iter()
        .find(|(suffix, _)| *suffix == extension)
        .map(|(_, hint)| *hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_suffixes_to_the_persisted_hints() {
        assert_eq!(lang_hint_for_path("src/a.ts"), Some("ts"));
        assert_eq!(lang_hint_for_path("intro.md"), Some("md"));
        assert_eq!(lang_hint_for_path("dir/main.PS1"), Some("ps1"));
        assert_eq!(lang_hint_for_path("foo.tsx"), Some("tsx"));
        assert_eq!(lang_hint_for_path(".env"), Some("env"));
    }

    #[test]
    fn unlisted_and_extensionless_names_have_no_hint() {
        assert_eq!(lang_hint_for_path(".gitignore"), None);
        assert_eq!(lang_hint_for_path("Makefile"), None);
        assert_eq!(lang_hint_for_path("greeting.txt"), None);
        assert_eq!(lang_hint_for_path("foo.constructor"), None);
    }
}
