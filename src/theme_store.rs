use crate::session;
use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const THEMES_DIR_NAME: &str = "syntax_highlight_modules";
pub const OVERRIDES_DIR_NAME: &str = "color_override";
pub const NAMED_THEMES_DIR_NAME: &str = "themes";
pub const ALTERNATE_THEMES_DIR_NAME: &str = "alternate_themes";
pub const PLAIN_TEXT_JSON: &str = "plain_text.json";

pub fn canonical_key_for_language(language:&str)->String{canonical_language_fallback(language).to_owned()}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeItemConfig {
    pub lexer_type: String,
    pub color: String,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub name: String,
    pub friendly_name: String,
    pub comment: String,
    pub lexer_id: String,
    pub extensions: Vec<String>,
    pub background_color: String,
    pub text_color: String,
    pub font_face: String,
    pub font_size: i32,
    pub line_number_background: String,
    pub line_number_color: String,
    pub font_bold: bool,
    pub font_italic: bool,
    pub line_number_bold: bool,
    pub line_number_italic: bool,
    pub keywords: HashMap<String, Vec<String>>,
    pub items: HashMap<String, ThemeItemConfig>,
    pub ai_panel_color: String,
    pub ai_panel_font_face: String,
    pub ai_panel_size: i32,
    pub ai_panel_bold: bool,
    pub ai_panel_italic: bool,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThemeFile {
    pub config: ThemeConfig,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct ResolvedThemeConfig {
    pub path: PathBuf,
    pub base_path: PathBuf,
    pub override_path: PathBuf,
    pub data: ThemeFile,
    pub from_override: bool,
}

#[derive(Debug, Clone)]
pub struct ThemeChoice {
    pub safe_name: String,
    pub display_name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ThemeStore {
    root: PathBuf,
}

impl ThemeStore {
    pub fn discover() -> Option<Self> {
        if let Some(dir) = env::var_os("UMBRA_THEME_DIR") {
            let path = PathBuf::from(dir);
            if path.is_dir() {
                return Some(Self { root: path });
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(parent) = exe.parent() {
                let path = parent.join(THEMES_DIR_NAME);
                if path.is_dir() && dir_is_writable(&path) {
                    return Some(Self { root: path });
                }
            }
        }
        if let Ok(cwd) = env::current_dir() {
            let path = cwd.join(THEMES_DIR_NAME);
            if path.is_dir() && dir_is_writable(&path) {
                return Some(Self { root: path });
            }
        }
        let user_themes = session::data_dir().join(THEMES_DIR_NAME);
        if let Some(system_themes) = find_system_themes_dir() {
            // Seed any missing shipped JSON themes into the user's writable directory
            // without overwriting existing user themes or overrides.
            if copy_missing_files_recursive(&system_themes, &user_themes).is_ok() && user_themes.is_dir() {
                return Some(Self { root: user_themes });
            }
            if user_themes.is_dir() {
                return Some(Self { root: user_themes });
            }
            return Some(Self { root: system_themes });
        }
        if user_themes.is_dir() {
            return Some(Self { root: user_themes });
        }
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(THEMES_DIR_NAME);
        manifest.is_dir().then_some(Self { root: manifest })
    }

    pub fn at(root: impl Into<PathBuf>) -> Self { Self { root: root.into() } }
    pub fn root(&self) -> &Path { &self.root }
    pub fn overrides_dir(&self) -> PathBuf { self.root.join(OVERRIDES_DIR_NAME) }

    pub fn list_languages(&self) -> io::Result<Vec<String>> {
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.is_file() && path.extension().and_then(|v|v.to_str()).map(|v|v.eq_ignore_ascii_case("json")).unwrap_or(false) { paths.push(path); }
        }
        for base in [self.root.join(NAMED_THEMES_DIR_NAME), self.root.join(ALTERNATE_THEMES_DIR_NAME)] {
            paths.extend(json_files_recursive(&base)?);
        }
        for path in paths {
            let Ok(file)=load_theme_file(&path) else { continue };
            let key=if file.config.name.trim().is_empty(){canonical_language_fallback(&file.config.friendly_name).to_owned()}else{file.config.name.trim().to_ascii_lowercase()};
            let display=if file.config.friendly_name.trim().is_empty(){display_theme_name(&key)}else{file.config.friendly_name.clone()};
            by_key.entry(key).or_insert(display);
        }
        let mut out:Vec<_>=by_key.into_values().collect();
        out.sort_by(|a,b|a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        if let Some(i)=out.iter().position(|v|v.eq_ignore_ascii_case("Plain text")){let p=out.remove(i);out.insert(0,p);}
        Ok(out)
    }

    pub fn resolve(&self, settings: &Settings, language: &str) -> io::Result<Option<ResolvedThemeConfig>> {
        let plain = self.root.join(PLAIN_TEXT_JSON);
        let module = self.find_default_module(language).unwrap_or_else(|| plain.clone());
        let canonical = self
            .canonical_name(language)
            .unwrap_or_else(|| canonical_language_fallback(language).to_owned());
        let per_lang = settings
            .active_themes
            .get(&canonical)
            .or_else(|| settings.active_themes.get(language))
            .or_else(|| settings.active_themes.get(&language.to_ascii_lowercase()));
        let active = match per_lang {
            Some(name) if name.is_empty() || name.eq_ignore_ascii_case("default") => None,
            Some(name) => Some(name.clone()),
            None => settings
                .active_themes
                .get("*")
                .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("default"))
                .cloned(),
        };

        let base = if let Some(name) = active {
            self.theme_path(language, &name).unwrap_or(module)
        } else {
            module
        };
        if !base.is_file() {
            return Ok(None);
        }
        let override_path = self.override_path_for(&base);
        let (target, from_override, data) = if override_path.is_file() {
            match load_theme_file(&override_path) {
                Ok(data) => (override_path.clone(), true, data),
                Err(_) => (base.clone(), false, load_theme_file(&base)?),
            }
        } else {
            (base.clone(), false, load_theme_file(&base)?)
        };
        Ok(Some(ResolvedThemeConfig {
            path: target,
            base_path: base,
            override_path,
            data,
            from_override,
        }))
    }

    pub fn list_themes(&self, language: &str) -> io::Result<Vec<ThemeChoice>> {
        let mut out = Vec::new();
        for base in [
            self.root.join(NAMED_THEMES_DIR_NAME),
            self.root.join(ALTERNATE_THEMES_DIR_NAME),
        ] {
            for path in json_files_recursive(&base)? {
                let Ok(file) = load_theme_file(&path) else {
                    continue;
                };
                if !config_matches_language(&file.config, language) {
                    continue;
                }
                let safe_name = path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default()
                    .to_owned();
                if out
                    .iter()
                    .any(|x: &ThemeChoice| x.safe_name.eq_ignore_ascii_case(&safe_name))
                {
                    continue;
                }
                let display_name = display_theme_name(&safe_name);
                out.push(ThemeChoice {
                    safe_name,
                    display_name,
                    path,
                });
            }
        }
        out.sort_by(|a, b| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        });
        Ok(out)
    }

    /// Lists language-specific themes first, followed by all other installed file themes
    /// and built-in Umbra themes so every theme works across any language.
    pub fn list_all_themes(&self, language: &str) -> io::Result<Vec<ThemeChoice>> {
        let mut out = self.list_themes(language)?;

        let mut extra_files = Vec::new();
        for base in [
            self.root.join(NAMED_THEMES_DIR_NAME),
            self.root.join(ALTERNATE_THEMES_DIR_NAME),
        ] {
            for path in json_files_recursive(&base)? {
                if load_theme_file(&path).is_err() {
                    continue;
                }
                let safe_name = path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default()
                    .to_owned();
                let display_name = display_theme_name(&safe_name);
                let already = out.iter().chain(extra_files.iter()).any(|x: &ThemeChoice| {
                    x.safe_name.eq_ignore_ascii_case(&safe_name)
                        || x.display_name.eq_ignore_ascii_case(&display_name)
                });
                if !already {
                    extra_files.push(ThemeChoice {
                        safe_name,
                        display_name,
                        path,
                    });
                }
            }
        }
        extra_files.sort_by(|a, b| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        });
        out.extend(extra_files);

        Ok(out)
    }

    pub fn theme_path(&self, language: &str, safe_name: &str) -> Option<PathBuf> {
        let wanted = safe_name.trim_end_matches(".json");
        let wanted_display = display_theme_name(wanted);
        let mut fallback = None;

        for base in [
            self.root.join(NAMED_THEMES_DIR_NAME),
            self.root.join(ALTERNATE_THEMES_DIR_NAME),
        ] {
            let Ok(paths) = json_files_recursive(&base) else {
                continue;
            };
            for path in paths {
                let stem = path.file_stem().and_then(|v| v.to_str()).unwrap_or_default();
                let matches_name = stem.eq_ignore_ascii_case(wanted)
                    || display_theme_name(stem).eq_ignore_ascii_case(&wanted_display);
                if !matches_name {
                    continue;
                }
                let Ok(file) = load_theme_file(&path) else {
                    continue;
                };
                if config_matches_language(&file.config, language) {
                    return Some(path);
                }
                if fallback.is_none() {
                    fallback = Some(path);
                }
            }
        }

        fallback
    }

    pub fn override_path_for(&self, source: &Path) -> PathBuf {
        let stem = source.file_stem().and_then(|v|v.to_str()).unwrap_or("theme").replace("_override", "");
        let rel = source.strip_prefix(&self.root).ok();
        let filename = if let Some(rel) = rel {
            let parts: Vec<_> = rel.components().collect();
            if parts.len() >= 3 {
                let lang = parts[parts.len()-2].as_os_str().to_string_lossy();
                format!("{lang}_{stem}_override.json")
            } else { format!("{stem}_override.json") }
        } else { format!("{stem}_override.json") };
        self.overrides_dir().join(filename)
    }

    pub fn write_override(&self, source: &Path, data: &ThemeFile) -> io::Result<PathBuf> {
        fs::create_dir_all(self.overrides_dir())?;
        let path = self.override_path_for(source);
        write_atomic_json(&path, data)?;
        Ok(path)
    }

    pub fn revert_override(&self, source: &Path) -> io::Result<bool> {
        let path = self.override_path_for(source);
        if path.exists() { fs::remove_file(path)?; return Ok(true); }
        Ok(false)
    }

    pub fn commit_override(&self, source: &Path) -> io::Result<bool> {
        let path = self.override_path_for(source);
        if !path.is_file() {
            return Ok(false);
        }
        let data = fs::read(&path)?;
        if let Some(parent) = source.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = source.with_extension("json.tmp");
        fs::write(&temp, data)?;
        if cfg!(windows) && source.exists() {
            fs::remove_file(source)?;
        }
        fs::rename(&temp, source)?;
        fs::remove_file(path)?;
        Ok(true)
    }

    pub fn save_current_as_theme(&self, settings: &mut Settings, language: &str, display_name: &str) -> io::Result<Option<String>> {
        let safe = safe_theme_name(display_name);
        if safe.is_empty() { return Ok(None); }
        let Some(current) = self.resolve(settings, language)? else { return Ok(None); };
        let canonical = current.data.config.name.trim();
        let folder = if canonical.is_empty() { canonical_language_fallback(language) } else { canonical };
        let dir = self.root.join(NAMED_THEMES_DIR_NAME).join(folder);
        fs::create_dir_all(&dir)?;
        let target = dir.join(format!("{safe}.json"));
        write_atomic_json(&target, &current.data)?;
        settings.active_themes.insert(folder.to_owned(), safe.clone());
        Ok(Some(safe))
    }

    pub fn save_theme_data(&self, settings:&mut Settings, language:&str, display_name:&str, data:&ThemeFile)->io::Result<Option<String>>{
        let safe=safe_theme_name(display_name);if safe.is_empty(){return Ok(None);}
        let folder=if data.config.name.trim().is_empty(){canonical_language_fallback(language)}else{data.config.name.trim()};
        let dir=self.root.join(NAMED_THEMES_DIR_NAME).join(folder);fs::create_dir_all(&dir)?;
        let target=dir.join(format!("{safe}.json"));write_atomic_json(&target,data)?;
        settings.active_themes.insert(folder.to_owned(),safe.clone());Ok(Some(safe))
    }

    pub fn delete_theme(&self, settings: &mut Settings, language: &str, safe_name: &str) -> io::Result<bool> {
        let Some(path) = self.theme_path(language,safe_name) else { return Ok(false); };
        let override_path = self.override_path_for(&path);
        if override_path.exists(){let _=fs::remove_file(override_path);}
        fs::remove_file(path)?;
        settings.active_themes.retain(|_,v| !v.eq_ignore_ascii_case(safe_name));
        Ok(true)
    }

    fn canonical_name(&self, language: &str) -> Option<String> {
        self.find_default_module(language)
            .and_then(|p| load_theme_file(&p).ok())
            .map(|f| f.config.name)
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                self.list_themes(language).ok()?.into_iter().find_map(|c| load_theme_file(&c.path).ok().map(|f|f.config.name).filter(|v|!v.trim().is_empty()))
            })
    }

    fn find_default_module(&self, language: &str) -> Option<PathBuf> {
        let entries = fs::read_dir(&self.root).ok()?;
        for e in entries.flatten() {
            let path = e.path();
            let is_json = path
                .extension()
                .and_then(|v| v.to_str())
                .map(|v| v.eq_ignore_ascii_case("json"))
                .unwrap_or(false);
            if !path.is_file() || !is_json {
                continue;
            }
            let Ok(file) = load_theme_file(&path) else {
                continue;
            };
            if config_matches_language(&file.config, language) {
                return Some(path);
            }
        }
        // The current Python tree may intentionally keep the only language definition in a theme file.
        for base in [
            self.root.join(NAMED_THEMES_DIR_NAME),
            self.root.join(ALTERNATE_THEMES_DIR_NAME),
        ] {
            let Ok(paths) = json_files_recursive(&base) else {
                continue;
            };
            for path in paths {
                let Ok(file) = load_theme_file(&path) else {
                    continue;
                };
                if config_matches_language(&file.config, language) {
                    return Some(path);
                }
            }
        }
        None
    }
}

pub fn load_theme_file(path: &Path) -> io::Result<ThemeFile> {
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".umbra_write_probe_{}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn find_system_themes_dir() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(|p| p.parent()) {
            let candidate = prefix
                .join("share")
                .join("umbra-code-editor")
                .join(THEMES_DIR_NAME);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    let system_default = Path::new("/usr/share/umbra-code-editor").join(THEMES_DIR_NAME);
    system_default.is_dir().then_some(system_default)
}

fn copy_missing_files_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_missing_files_recursive(&entry.path(), &target)?;
        } else if !target.exists() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write_atomic_json(path: &Path, data: &ThemeFile) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, text)?;
    if cfg!(windows) && path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(temp, path)
}

fn json_files_recursive(root:&Path)->io::Result<Vec<PathBuf>>{
    let mut out=Vec::new();
    if !root.is_dir(){return Ok(out);}
    let mut stack=vec![root.to_path_buf()];
    while let Some(dir)=stack.pop(){
        for e in fs::read_dir(dir)?{
            let path=e?.path();
            if path.is_dir(){stack.push(path);}else if path.extension().and_then(|v|v.to_str()).map(|v|v.eq_ignore_ascii_case("json")).unwrap_or(false){out.push(path);}
        }
    }
    Ok(out)
}

fn config_matches_language(c: &ThemeConfig, language: &str) -> bool {
    let lang=language.trim().to_ascii_lowercase();
    let name=c.name.trim().to_ascii_lowercase();
    let friendly=c.friendly_name.trim().to_ascii_lowercase();
    if name==lang || friendly==lang {return true;}
    language_aliases(language).iter().any(|alias| name==*alias || friendly==*alias)
}

fn language_aliases(language:&str)->Vec<String>{
    match language.trim().to_ascii_lowercase().as_str(){
        "plain text"|"text"=>vec!["text".into(),"plain text".into(),"plain_text".into()],
        "c++"|"cpp"=>vec!["cpp".into(),"c++".into()],
        "c#"|"csharp"=>vec!["csharp".into(),"c#".into(),"cs".into()],
        "javascript"=>vec!["javascript".into(),"js".into()],
        "typescript"=>vec!["typescript".into(),"ts".into()],
        other=>vec![other.to_owned()],
    }
}

fn canonical_language_fallback(language:&str)->&str{
    match language.trim().to_ascii_lowercase().as_str(){
        "plain text"|"text"=>"text","c++"|"cpp"=>"cpp","c#"|"csharp"=>"csharp","javascript"=>"javascript","typescript"=>"typescript",
        "python"=>"python","rust"=>"rust","c"=>"c","java"=>"java","html"=>"html","css"=>"css","markdown"=>"markdown","json"=>"json","toml"=>"toml","yaml"=>"yaml","pascal"=>"pascal",_=>"text"
    }
}

fn display_theme_name(name:&str)->String {
    name.replace('_', " ").split_whitespace().map(|part|{let mut c=part.chars();match c.next(){Some(first)=>first.to_uppercase().collect::<String>()+c.as_str(),None=>String::new()}}).collect::<Vec<_>>().join(" ")
}

fn safe_theme_name(name:&str)->String{
    name.trim().to_ascii_lowercase().chars().map(|c|if c.is_ascii_alphanumeric(){c}else if c.is_whitespace()||c=='-'{'_'}else{'\0'}).filter(|c|*c!='\0').collect::<String>().trim_matches('_').to_owned()
}

#[cfg(test)]
mod tests{
    use super::*;
    use tempfile::tempdir;

    fn write(path:&Path,text:&str){if let Some(p)=path.parent(){fs::create_dir_all(p).unwrap();}fs::write(path,text).unwrap();}

    #[test]
    fn python_override_naming_matches_original_umbra(){
        let d=tempdir().unwrap();let s=ThemeStore::at(d.path());
        let p=d.path().join("themes").join("Python").join("Harvest_78.json");
        assert_eq!(s.override_path_for(&p).file_name().unwrap().to_string_lossy(),"Python_Harvest_78_override.json");
    }

    #[test]
    fn resolution_prefers_active_theme_override(){
        let d=tempdir().unwrap();
        write(&d.path().join("plain_text.json"),r##"{"config":{"name":"text","friendly_name":"Plain text","background_color":"#FFFFFF"}}"##);
        write(&d.path().join("themes/Python/Harvest_78.json"),r##"{"config":{"name":"python","friendly_name":"Python","background_color":"#111111"}}"##);
        write(&d.path().join("color_override/Python_Harvest_78_override.json"),r##"{"config":{"name":"python","friendly_name":"Python","background_color":"#222222"}}"##);
        let mut settings=Settings::default();settings.active_themes.insert("python".into(),"Harvest_78".into());
        let r=ThemeStore::at(d.path()).resolve(&settings,"Python").unwrap().unwrap();
        assert!(r.from_override);assert_eq!(r.data.config.background_color,"#222222");
    }

    #[test]
    fn round_trip_preserves_unknown_python_fields_and_lexer_items(){
        let d=tempdir().unwrap();let p=d.path().join("themes/Python/x.json");
        write(&p,r##"{"config":{"name":"python","friendly_name":"Python","lexer_id":"STC_LEX_PYTHON","items":{"Magic":{"lexer_type":"STC_P_DECORATOR","color":"#123456","custom":7}},"future_setting":{"x":1}}}"##);
        let store=ThemeStore::at(d.path());let data=load_theme_file(&p).unwrap();store.write_override(&p,&data).unwrap();
        let out=load_theme_file(&store.override_path_for(&p)).unwrap();
        assert_eq!(out.config.lexer_id,"STC_LEX_PYTHON");assert!(out.config.items.contains_key("Magic"));assert!(out.config.extra.contains_key("future_setting"));assert!(out.config.items["Magic"].extra.contains_key("custom"));
    }

    #[test]
    fn python_font_line_number_ai_and_keyword_settings_round_trip(){
        let d=tempdir().unwrap();let p=d.path().join("plain_text.json");
        write(&p,r##"{"config":{"name":"text","friendly_name":"Plain text","lexer_id":"STC_LEX_NULL","background_color":"#101112","text_color":"#E0E1E2","font_face":"Cascadia Mono","font_size":17,"font_bold":true,"font_italic":true,"line_number_background":"#202122","line_number_color":"#A0A1A2","line_number_bold":true,"line_number_italic":true,"ai_panel_color":"#ABCDEF","ai_panel_font_face":"Segoe UI Variable Text","ai_panel_size":15,"ai_panel_bold":true,"ai_panel_italic":true,"keywords":{"0":["alpha"],"1":["Beta"]}}}"##);
        let data=load_theme_file(&p).unwrap();let c=&data.config;
        assert_eq!(c.font_face,"Cascadia Mono");assert_eq!(c.font_size,17);assert!(c.font_bold&&c.font_italic);
        assert!(c.line_number_bold&&c.line_number_italic);assert_eq!(c.ai_panel_color,"#ABCDEF");assert_eq!(c.ai_panel_size,15);assert!(c.ai_panel_bold&&c.ai_panel_italic);
        assert_eq!(c.keywords["0"],vec!["alpha"]);assert_eq!(c.keywords["1"],vec!["Beta"]);
    }

    #[test]
    fn json_themes_resolve_across_any_language() {
        let d = tempdir().unwrap();
        write(
            &d.path().join("plain_text.json"),
            r##"{"config":{"name":"text","friendly_name":"Plain text","background_color":"#FFFFFF","text_color":"#000000"}}"##,
        );
        write(
            &d.path().join("themes/Python/Harvest_78.json"),
            r##"{"config":{"name":"python","friendly_name":"Python","background_color":"#2B2017","text_color":"#D4C5A9"}}"##,
        );
        write(
            &d.path().join("themes/Green_Retro.json"),
            r##"{"config":{"name":"text","friendly_name":"Green Retro","background_color":"#07110A","text_color":"#9BE09B"}}"##,
        );
        let store = ThemeStore::at(d.path());

        let all = store.list_all_themes("Plain Text").unwrap();
        assert!(all.iter().any(|t| t.display_name == "Harvest 78"));
        assert!(all.iter().any(|t| t.display_name == "Green Retro"));

        let mut settings = Settings::default();
        settings.active_themes.insert("*".into(), "Green Retro".into());
        let resolved = store.resolve(&settings, "Rust").unwrap().unwrap();
        assert_eq!(resolved.data.config.background_color, "#07110A");

        settings.active_themes.insert("*".into(), "Harvest_78".into());
        let resolved = store.resolve(&settings, "Plain Text").unwrap().unwrap();
        assert_eq!(resolved.data.config.background_color, "#2B2017");

        // Per-language "Default" overrides wildcard fallback for that language only.
        settings.active_themes.insert("text".into(), "Default".into());
        let plain_default = store.resolve(&settings, "Plain Text").unwrap().unwrap();
        assert_eq!(plain_default.data.config.background_color, "#FFFFFF");
        let rust_still_uses_wildcard = store.resolve(&settings, "Rust").unwrap().unwrap();
        assert_eq!(rust_still_uses_wildcard.data.config.background_color, "#2B2017");
    }
}
