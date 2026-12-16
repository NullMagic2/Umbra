//! User-invoked build commands. Settings live in the user's configuration,
//! never in a project file that can supply commands merely by being opened.
pub mod cargo;
use super::*;
use crate::app::AppModel;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Options {
    pub build: String,
    pub build_flags: String,
    pub run: String,
    pub run_args: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Commands {
    pub cargo: HashMap<String, cargo::CargoOptions>,
    pub defaults: HashMap<String, Options>,
    pub projects: HashMap<String, HashMap<String, Options>>,
}

impl Commands {
    pub fn options(&self, key: &str, language: &str) -> (Options, Options) {
        let defaults = self.defaults.get(language).cloned().unwrap_or_default();
        let project = self
            .projects
            .get(key)
            .and_then(|m| m.get(language))
            .cloned()
            .unwrap_or_default();
        (defaults, project)
    }

    pub fn set(&mut self, key: &str, language: &str, defaults: Options, project: Options) {
        let update = |map: &mut HashMap<String, Options>, options: Options| {
            if options == Options::default() {
                map.remove(language);
            } else {
                map.insert(language.into(), options);
            }
        };
        update(&mut self.defaults, defaults);
        if !key.is_empty() {
            let map = self.projects.entry(key.into()).or_default();
            update(map, project);
            if map.is_empty() {
                self.projects.remove(key);
            }
        }
    }
}

// Parse arguments before substituting paths. Quotes group words, and shell
// operators remain literal arguments. Scripts can select their interpreter.
fn words(text: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            started = true;
            quote = Some(c);
        } else if quote.is_none() && c.is_whitespace() {
            if started {
                args.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            started = true;
            if c == '\\'
                && quote != Some('\'')
                && chars.peek().is_some_and(|n| {
                    Some(*n) == quote
                        || (quote.is_none() && (n.is_whitespace() || matches!(*n, '\'' | '"')))
                })
            {
                word.push(chars.next().unwrap());
            } else {
                word.push(c);
            }
        }
    }
    if quote.is_some() {
        return Err("Close the quotation mark in the command or arguments.".into());
    }
    if started {
        args.push(word);
    }
    Ok(args)
}

impl Options {
    pub fn validate(&self) -> Result<(), String> {
        for field in [&self.build, &self.build_flags, &self.run, &self.run_args] {
            words(field)?;
        }
        Ok(())
    }
    pub fn resolve(mut self, project: Options) -> Self {
        for (field, local) in [
            (&mut self.build, project.build),
            (&mut self.build_flags, project.build_flags),
            (&mut self.run, project.run),
            (&mut self.run_args, project.run_args),
        ] {
            if !local.trim().is_empty() {
                *field = local;
            }
        }
        self
    }
}

// Defaults must keep pointing at the same file in other projects. Project
// commands can travel with the folder, and ./ prevents a PATH lookup.
pub fn selected_command(path: &Path, project: Option<&Path>) -> Result<String, String> {
    let relative = project
        .filter(|root| !root.as_os_str().is_empty())
        .and_then(|root| path.strip_prefix(root).ok())
        .map(|p| Path::new(".").join(p));
    let name = relative
        .as_deref()
        .unwrap_or(path)
        .to_str()
        .ok_or("The script path must be UTF-8.")?;
    // Quote for words(), not a shell. Do not turn a path into extra arguments.
    if name.contains(['\n', '\r']) {
        return Err("A command path cannot contain a line break.".into());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\'))
    {
        Ok(format!("'{}'", name.replace('\'', "'\\''")))
    } else {
        Ok(name.to_owned())
    }
}

// Executables use the OS loader. For ordinary script files prefer the
// declared interpreter, including its optional argument, over the suffix.
fn script_interpreter(path: &Path) -> Option<(String, Option<String>)> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 {
            return None;
        }
    }
    let mut header = [0; 256];
    let n = std::fs::File::open(path).ok()?.read(&mut header).ok()?;
    if header[..n].starts_with(b"#!") {
        let first = header[2..n].split(|b| *b == b'\n').next()?;
        let line = std::str::from_utf8(first).ok()?.trim();
        let (program, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if !program.is_empty() {
            return Some((program.into(), (!arg.is_empty()).then(|| arg.trim().into())));
        }
    }
    let program = match path.extension()?.to_str()? {
        "sh" | "bash" => "bash",
        "zsh" => "zsh",
        "fish" => "fish",
        "py" | "py3" => "python3",
        "js" | "mjs" | "cjs" => "node",
        "rb" => "ruby",
        "pl" => "perl",
        "php" => "php",
        "lua" => "lua",
        _ => return None,
    };
    Some((program.into(), None))
}

pub struct Target {
    pub language: String,
    pub key: String,
    pub root: PathBuf,
    pub file: Option<PathBuf>,
}

impl Target {
    pub fn current(model: &AppModel) -> Self {
        let doc = model.active_document();
        let file = doc
            .and_then(|d| d.path.as_ref())
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()));
        let mut root = model.tool_working_directory().unwrap_or_default();
        let project =
            model.has_open_project() && file.as_ref().is_none_or(|p| p.starts_with(&root));
        if !project && let Some(path) = &file {
            root = detect_project(path, None)
                .map(|p| p.root)
                .unwrap_or_else(|| path.parent().unwrap_or(path).to_path_buf());
        }
        let mut language = doc.map_or("Plain Text", |d| d.language.as_str());
        if language.eq_ignore_ascii_case("plain text") {
            language = "Plain Text";
        }
        if !doc.is_some_and(|d| d.manual_language)
            && (file.is_none()
                || matches!(language, "Markdown" | "Plain Text" | "TOML")
                || file
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .is_some_and(|f| f == "Cargo.toml" || f == "build.sh"))
            && root.join("Cargo.toml").is_file()
        {
            language = "Rust";
        }
        let key = if project && model.settings.active_project_file.is_some() {
            model.directory_permission_key()
        } else if root.as_os_str().is_empty() {
            String::new()
        } else {
            format!(
                "dir:{}",
                root.canonicalize()
                    .unwrap_or_else(|_| root.clone())
                    .display()
            )
        };
        Self {
            language: language.into(),
            key,
            root,
            file,
        }
    }

    fn args(&self, text: &str) -> Result<Vec<String>, String> {
        words(text)?
            .into_iter()
            .map(|v| match v.as_str() {
                "{file}" => self
                    .file
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .ok_or_else(|| "Save the file first.".into()),
                "{root}" => Ok(self.root.to_string_lossy().into_owned()),
                _ => Ok(v),
            })
            .collect()
    }

    pub fn plan(&self, mode: Mode, options: &Options) -> Result<(BuildPlan, Vec<String>), String> {
        if !self.root.is_dir() {
            return Err("Open a project or save a file first.".into());
        }
        let running = mode == Mode::Run;
        let command = if running {
            &options.run
        } else {
            &options.build
        };
        let mut args = self.args(command)?.into_iter();
        if let Some(mut program) = args.next() {
            let mut args: Vec<_> = args.collect();
            if !program.contains('/')
                && program.ends_with(".sh")
                && self.root.join(&program).is_file()
            {
                program = format!("./{program}");
            }
            if program.contains('/')
                && let Some((interpreter, arg)) = script_interpreter(&self.root.join(&program))
            {
                args.insert(0, program);
                if let Some(arg) = arg {
                    args.insert(0, arg);
                }
                program = interpreter;
            }
            if Path::new(&program)
                .file_name()
                .is_some_and(|n| n == "cargo")
                && args
                    .first()
                    .is_some_and(|s| s == if running { "run" } else { "build" })
                && !args.iter().any(|s| s == "--")
            {
                args.extend(self.args(&options.build_flags)?);
                let step = Step {
                    program,
                    args,
                    cwd: self.root.clone(),
                };
                let run_args = if running {
                    self.args(&options.run_args)?
                } else {
                    Vec::new()
                };
                return Ok((BuildPlan::new("cargo", vec![step], running), run_args));
            }
            args.extend(self.args(if running {
                &options.run_args
            } else {
                &options.build_flags
            })?);
            let step = Step {
                program,
                args,
                cwd: self.root.clone(),
            };
            return Ok((BuildPlan::new("custom", vec![step], running), Vec::new()));
        }
        // A selected workspace target belongs to the open root, even while
        // editing a member's source file.
        let source = if self.language == "Rust" && self.root.join("Cargo.toml").is_file() {
            &self.root
        } else {
            self.file.as_ref().unwrap_or(&self.root)
        };
        let mut plan = plan_build(
            source,
            Some(&self.root),
            mode,
            None,
            &self.args(&options.build_flags)?,
            false,
        )?;
        if running && plan.kind == "cargo" {
            // Keep output options supplied directly in a custom cargo build
            // command, as well as those in the separate build flags field.
            if !options.build.is_empty() {
                let (build, _) = self.plan(Mode::Build, options)?;
                if build.kind == "cargo" {
                    plan = build;
                }
            }
            plan.kind = cargo::RUN_ARTIFACT;
        }
        if running && plan.kind == "script" {
            return Err(
                "Set a Run command for this script project in Build and Run Settings.".into(),
            );
        }
        Ok((
            plan,
            if running {
                self.args(&options.run_args)?
            } else {
                Vec::new()
            },
        ))
    }
}

pub fn execute(
    mode: Mode,
    plan: BuildPlan,
    args: Vec<String>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
    stream: &mut dyn FnMut(&str),
) -> (String, String) {
    let label = if mode == Mode::Run { "Run" } else { "Build" };
    let mut output = format!("{}\n", plan.steps[0].cwd.display());
    // Resolve the artifact on the command worker so reading workspace
    // metadata never blocks the UI or launches a compiler.
    let mut plan = if mode == Mode::Run && (plan.kind == cargo::RUN_ARTIFACT || plan.binary.is_some()) {
        let step = &plan.steps[0];
        let path = match plan.binary {
            Some(path) => path,
            None => match cargo::executable(step, cancel) {
                Ok(path) => path,
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    return ("Run cancelled".into(), output);
                }
                Err(err) => return ("Run failed".into(), format!("{output}{err}")),
            },
        };
        if !path.is_file() {
            return (
                "Run failed".into(),
                format!(
                    "{output}Executable not found at {}.\nBuild this target first or check the build folder and profile in Build and Run Settings.",
                    path.display()
                ),
            );
        }
        BuildPlan::new(
            "run",
            vec![Step {
                program: path.to_string_lossy().into_owned(),
                args: Vec::new(),
                cwd: step.cwd.clone(),
            }],
            true,
        )
    } else {
        plan
    };
    // Only a build-and-launch step needs post-build binary discovery. In
    // particular, never scan an unrelated target/ tree after Cargo exits.
    if mode == Mode::Build || plan.runs_itself {
        plan.cargo_dir = None;
        plan.output_dir = None;
    }
    let mut run = |plan: &BuildPlan, arguments: &[String]| {
        let result = run_build(
            plan,
            None,
            arguments,
            None,
            cancel,
            label,
            progress,
            Some(stream),
        );
        for entry in &result.report {
            for key in ["command", "stderr", "stdout", "error", "signal"] {
                if let Some(text) = entry[key].as_str() {
                    if key == "command" {
                        output.push_str("$ ");
                    }
                    output.push_str(text.trim_end());
                    output.push('\n');
                }
            }
            if let Some(code) = entry["exit_code"].as_i64() {
                output.push_str(&format!("Exit code {code}\n\n"));
            }
        }
        result
    };
    let mut result = run(&plan, &args);
    if result.ok && mode == Mode::Run && !plan.runs_itself {
        let Some(bin) = result.binary else {
            return (
                "Run failed".into(),
                format!("{output}Set the executable in Build and Run Settings."),
            );
        };
        let step = Step {
            program: bin.to_string_lossy().into_owned(),
            args,
            cwd: plan.steps[0].cwd.clone(),
        };
        result = run(&BuildPlan::new("run", vec![step], true), &[]);
    }
    let state = if result.cancelled {
        "cancelled"
    } else if result.ok {
        "succeeded"
    } else {
        "failed"
    };
    (format!("{label} {state}"), output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_fields_inherit_per_language_after_reload() {
        let mut settings = Commands::default();
        let base = Options {
            build: "cargo build".into(),
            run: "cargo run".into(),
            ..Default::default()
        };
        let local = Options {
            build: "build.sh".into(),
            run_args: "--verbose".into(),
            ..Default::default()
        };
        settings.set("project", "Rust", base.clone(), local.clone());
        let saved = serde_json::to_string(&settings).unwrap();
        let loaded: Commands = serde_json::from_str(&saved).unwrap();
        let (defaults, overrides) = loaded.options("project", "Rust");
        let resolved = defaults.resolve(overrides);
        assert_eq!(resolved.build, local.build);
        assert_eq!(resolved.run, base.run);
        assert_eq!(resolved.run_args, local.run_args);
        assert_eq!(loaded.options("other", "Rust"), (base, Options::default()));
        assert_eq!(loaded.options("project", "Python"), Default::default());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_script_overrides_cargo_and_run_receives_quoted_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("test project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(
            root.join("build.sh"),
            r#"printf 'flag=%s+%s' "$1" "$2" > result"#,
        )
        .unwrap();
        let target = Target {
            file: Some(root.join("main.rs")),
            key: root.display().to_string(),
            root,
            language: "Rust".into(),
        };
        let mut options = Options {
            build: "build.sh".into(),
            build_flags: r#"--option "two words""#.into(),
            run: "printf '%s %s'".into(),
            run_args: "'two words' {file}".into(),
        };
        let run = |mode, opts: &Options| {
            let (plan, args) = target.plan(mode, opts).unwrap();
            execute(
                mode,
                plan,
                args,
                &AtomicBool::new(false),
                &mut |_| {},
                &mut |_| {},
            )
        };
        let (status, output) = run(Mode::Build, &options);
        assert_eq!(status, "Build succeeded", "{output}");
        assert_eq!(
            std::fs::read_to_string(target.root.join("result")).unwrap(),
            "flag=--option+two words"
        );
        let (status, output) = run(Mode::Run, &options);
        assert_eq!(status, "Run succeeded", "{output}");
        assert!(output.contains(&format!(
            "two words {}",
            target.root.join("main.rs").display()
        )));
        options.run = "false".into();
        assert_eq!(run(Mode::Run, &options).0, "Run failed");
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn independently_selected_build_and_run_scripts_receive_the_active_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project with spaces");
        std::fs::create_dir(&root).unwrap();
        let build = root.join("compile 'fast' build.sh");
        let run = dir.path().join("launch tool");
        std::fs::write(&build, r#"printf '%s|%s' "$1" "$2" > built"#).unwrap();
        std::fs::write(
            &run,
            "#!/usr/bin/env sh\nprintf '%s|%s' \"$1\" \"$2\" > started",
        )
        .unwrap();
        let file = root.join("source file.rs");
        let target = Target {
            file: Some(file.clone()),
            root: root.clone(),
            key: "project".into(),
            language: "Rust".into(),
        };
        let options = Options {
            build: selected_command(&build, Some(&root)).unwrap(),
            build_flags: "--verbose {file}".into(),
            run: selected_command(&run, None).unwrap(),
            run_args: "{file} 'two words'".into(),
        };
        assert_eq!(
            words(&options.build).unwrap(),
            ["./compile 'fast' build.sh"]
        );
        assert_eq!(selected_command(&run, Some(&root)).unwrap(), options.run);
        assert_eq!(words(&options.run).unwrap(), [run.to_str().unwrap()]);
        assert_eq!(
            words(&selected_command(&build, None).unwrap()).unwrap(),
            [build.to_str().unwrap()]
        );
        let perform = |mode| {
            let (plan, args) = target.plan(mode, &options).unwrap();
            execute(
                mode,
                plan,
                args,
                &AtomicBool::new(false),
                &mut |_| {},
                &mut |_| {},
            )
        };
        assert!(!root.join("built").exists());
        assert_eq!(perform(Mode::Build).0, "Build succeeded");
        assert_eq!(
            std::fs::read_to_string(root.join("built")).unwrap(),
            format!("--verbose|{}", file.display())
        );
        assert!(!root.join("started").exists());
        assert_eq!(perform(Mode::Run).0, "Run succeeded");
        assert_eq!(
            std::fs::read_to_string(root.join("started")).unwrap(),
            format!("{}|two words", file.display())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_loader_respects_permissions_and_shebang_before_file_suffix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("start.py");
        std::fs::write(&script, "print(42)").unwrap();
        assert_eq!(script_interpreter(&script), Some(("python3".into(), None)));
        std::fs::write(&script, "#!/bin/sh -e\nexit 0").unwrap();
        assert_eq!(
            script_interpreter(&script),
            Some(("/bin/sh".into(), Some("-e".into())))
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(script_interpreter(&script).is_none());
    }
}
