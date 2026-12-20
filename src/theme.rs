//! Versioned, data-only colour themes, ported from external_theme.py. No code or URLs: version 1 holds colours,
//! version 2 may also name a font file kept beside the theme and one of the built-in layouts.
use std::collections::BTreeMap;
use std::path::Path;

pub const LAYOUTS: [&str; 2] = ["classic", "dial"];
const FONT_SUFFIXES: [&str; 2] = ["ttf", "otf"];
const MAX_FONT_BYTES: u64 = 2 * 1024 * 1024;

/// The built-in colours, by role. A theme overrides any of them.
pub const DEFAULT_COLORS: [(&str, &str); 12] = [
    ("background", "#101010"), ("surface", "#181818"), ("raised", "#272727"), ("border", "#3b3b3b"),
    ("text", "#eeeeee"), ("muted", "#aaaaaa"), ("accent", "#76b900"), ("accent_hover", "#8ed000"),
    ("accent_text", "#101500"), ("selection", "#253018"), ("danger", "#a92b35"), ("danger_hover", "#c23642"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub name: String,
    /// Every role in DEFAULT_COLORS, with the theme's values applied.
    pub colors: BTreeMap<String, String>,
    /// A font file name in the theme's folder.
    pub font: Option<String>,
    /// One of LAYOUTS.
    pub layout: String,
}

/// Reads and checks a theme file. The error is a sentence for the user.
pub fn load(path: &Path) -> Result<Theme, String> {
    let size = std::fs::metadata(path).map_err(|e| format!("Could not read the theme: {e}"))?.len();
    if size > 65536 {
        return Err("Theme files must be smaller than 64 KB.".into());
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("Could not read the theme: {e}"))?;
    let raw: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("Invalid theme JSON: {e}"))?;
    let unsupported = || "Unsupported theme schema_version; expected 1 or 2.".to_string();
    let raw = raw.as_object().ok_or_else(unsupported)?;
    let version = match raw.get("schema_version") {
        Some(v) if v.is_i64() && matches!(v.as_i64(), Some(1 | 2)) => v.as_i64().unwrap(),
        _ => return Err(unsupported()),
    };
    let allowed: &[&str] = if version == 2 { &["colors", "font", "layout", "name", "schema_version"] } else { &["colors", "name", "schema_version"] };
    if raw.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("Theme must contain only {}.", allowed.join(", ")));
    }
    let name = match raw.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.trim().is_empty() && n.chars().count() <= 80 => n.trim().to_string(),
        _ => return Err("Theme name must contain 1\u{2013}80 characters.".into()),
    };
    let given = raw.get("colors").and_then(|v| v.as_object())
        .filter(|c| !c.is_empty() && c.keys().all(|k| DEFAULT_COLORS.iter().any(|(role, _)| role == k)))
        .ok_or("Theme colors must use the documented palette keys.")?;
    let mut colors: BTreeMap<String, String> = DEFAULT_COLORS.iter().map(|(r, c)| (r.to_string(), c.to_string())).collect();
    for (key, value) in given {
        match value.as_str() {
            Some(v) if v.len() == 7 && v.starts_with('#') && v[1..].chars().all(|c| c.is_ascii_hexdigit()) => {
                colors.insert(key.clone(), v.to_string());
            }
            _ => return Err(format!("{key} must be a six-digit hex color, such as #76b900.")),
        }
    }
    let mut font = None;
    if let Some(value) = raw.get("font") {
        // A plain file name, so a theme can only use a font shipped in its own folder.
        let plain = value.as_str().filter(|f| Path::new(f).file_name().and_then(|n| n.to_str()) == Some(*f)
            && Path::new(f).extension().and_then(|e| e.to_str()).is_some_and(|e| FONT_SUFFIXES.contains(&e.to_ascii_lowercase().as_str())));
        let Some(name) = plain else {
            return Err("font must be the name of a .ttf or .otf file in the theme folder, such as Sora.ttf.".into());
        };
        let folder = path.parent().unwrap_or(Path::new("."));
        let Ok(meta) = std::fs::metadata(folder.join(name)).map(|m| (m.is_file(), m.len())) else {
            return Err(format!("The theme font {name} is missing from {}.", folder.display()));
        };
        if !meta.0 {
            return Err(format!("The theme font {name} is missing from {}.", folder.display()));
        }
        if meta.1 > MAX_FONT_BYTES {
            return Err("Theme fonts must be smaller than 2 MB.".into());
        }
        let mut head = [0u8; 4];
        let readable = std::fs::File::open(folder.join(name)).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_ok();
        if !readable || ![[0, 1, 0, 0], *b"OTTO", *b"true", *b"ttcf"].contains(&head) {
            return Err(format!("{name} is not a font ClipNest can read."));
        }
        font = Some(name.to_string());
    }
    let layout = match raw.get("layout") {
        None => "classic".to_string(),
        Some(v) => v.as_str().filter(|l| LAYOUTS.contains(l)).map(str::to_string)
            .ok_or_else(|| format!("layout must be one of: {}.", LAYOUTS.join(", ")))?,
    };
    Ok(Theme { name, colors, font, layout })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipnest-theme-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, value: serde_json::Value) -> PathBuf {
        let path = dir.join("theme.json");
        std::fs::write(&path, value.to_string()).unwrap();
        path
    }

    /// A minimal TrueType header; enough for the "is it a font" check.
    fn font(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), [0u8, 1, 0, 0, 0, 0, 0, 0]).unwrap();
    }

    #[test]
    fn version_2_theme_loads_its_font_and_layout_and_fills_missing_colours() {
        let dir = temp("v2");
        font(&dir, "Face.ttf");
        let theme = load(&write(&dir, json!({"schema_version": 2, "name": " Dial ", "font": "Face.ttf", "layout": "dial",
                                              "colors": {"accent": "#8fe03a"}}))).unwrap();
        assert_eq!(theme.name, "Dial");
        assert_eq!(theme.font.as_deref(), Some("Face.ttf"));
        assert_eq!(theme.layout, "dial");
        assert_eq!(theme.colors["accent"], "#8fe03a");
        assert_eq!(theme.colors["background"], "#101010");
        assert_eq!(theme.colors.len(), DEFAULT_COLORS.len());
    }

    #[test]
    fn version_2_theme_rejects_unsafe_or_unknown_values() {
        let dir = temp("bad");
        font(&dir, "Face.woff");
        for (field, message) in [(json!({"font": "../Face.ttf"}), "theme folder"), (json!({"font": "Face.woff"}), "theme folder"),
                                 (json!({"font": "Missing.ttf"}), "missing"), (json!({"layout": "spiral"}), "layout")] {
            let mut value = json!({"schema_version": 2, "name": "Dial", "colors": {"accent": "#8fe03a"}});
            value.as_object_mut().unwrap().extend(field.as_object().unwrap().clone());
            let error = load(&write(&dir, value)).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn version_1_theme_cannot_name_a_font_or_layout() {
        let dir = temp("v1");
        let error = load(&write(&dir, json!({"schema_version": 1, "name": "Old", "colors": {}, "layout": "dial"}))).unwrap_err();
        assert!(error.contains("only"), "{error}");
    }

    #[test]
    fn colours_names_and_versions_are_checked() {
        let dir = temp("colours");
        for (value, message) in [
            (json!({"schema_version": 3, "name": "X", "colors": {"accent": "#000000"}}), "schema_version"),
            (json!({"schema_version": 1, "name": "", "colors": {"accent": "#000000"}}), "name"),
            (json!({"schema_version": 1, "name": "X", "colors": {}}), "palette keys"),
            (json!({"schema_version": 1, "name": "X", "colors": {"glow": "#000000"}}), "palette keys"),
            (json!({"schema_version": 1, "name": "X", "colors": {"accent": "green"}}), "six-digit"),
        ] {
            let error = load(&write(&dir, value)).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
        std::fs::write(dir.join("theme.json"), "{not json").unwrap();
        assert!(load(&dir.join("theme.json")).unwrap_err().contains("Invalid theme JSON"));
    }

    #[test]
    fn a_file_that_is_not_a_font_is_refused() {
        let dir = temp("fake");
        std::fs::write(dir.join("Fake.ttf"), b"not a font").unwrap();
        let error = load(&write(&dir, json!({"schema_version": 2, "name": "X", "colors": {"accent": "#000000"}, "font": "Fake.ttf"}))).unwrap_err();
        assert!(error.contains("not a font"), "{error}");
    }

    #[test]
    fn the_shipped_dial_theme_loads() {
        let dial = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("ClipNest").join("themes").join("dial").join("dial.json");
        if dial.exists() {
            let theme = load(&dial).unwrap();
            assert_eq!((theme.name.as_str(), theme.layout.as_str(), theme.font.as_deref()), ("Dial", "dial", Some("Sora.ttf")));
        }
    }
}
