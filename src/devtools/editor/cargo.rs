//! Cargo workspace discovery and plans for the editor's Build and Run actions.
use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Profile {
    #[default]
    Debug,
    Release,
    Both,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CargoOptions {
    pub profile: Profile,
    pub directory: String,
    pub targets: Vec<CargoTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CargoTarget {
    pub package: String,
    pub kind: String,
    pub name: String,
}

impl CargoTarget {
    pub fn title(&self) -> String {
        format!("{}   ·   {}   ·   {}", self.package, self.kind, self.name)
    }
    pub fn runnable(&self) -> bool {
        matches!(self.kind.as_str(), "bin" | "example")
    }
}

// Only automatic editor Run uses this. Explicit commands and the agent's
// compile-and-run tool retain their own execution semantics.
pub const RUN_ARTIFACT: &str = "cargo-artifact";

pub struct Metadata {
    pub directory: PathBuf,
    pub targets: Vec<CargoTarget>,
    default_members: Vec<String>,
    default_runs: HashMap<String, String>,
}

pub fn discover(root: &Path) -> Result<Metadata, String> {
    metadata(root, "cargo", &[], &AtomicBool::new(false))
}

fn metadata(
    root: &Path,
    program: &str,
    flags: &[String],
    cancel: &AtomicBool,
) -> Result<Metadata, String> {
    let mut cmd = tool_command(program);
    cmd.current_dir(root).args([
        "metadata",
        "--no-deps",
        "--offline",
        "--format-version",
        "1",
    ]);
    if let Some(path) = flag_value(flags, "--manifest-path") {
        cmd.args(["--manifest-path", path]);
    }
    let result = run_process_with_progress(
        cmd,
        None,
        Some(Duration::from_secs(12)),
        cancel,
        "",
        &mut |_| {},
    );
    if !result.success() {
        return Err(result.spawn_error.unwrap_or_else(|| {
            if result.timed_out {
                "Cargo metadata timed out".into()
            } else {
                result
                    .stderr
                    .lines()
                    .next()
                    .unwrap_or("Cargo metadata unavailable")
                    .into()
            }
        }));
    }
    let data: Value = serde_json::from_str(&result.stdout).map_err(|e| e.to_string())?;
    let mut targets = Vec::new();
    let mut default_members = Vec::new();
    let mut default_runs = HashMap::new();
    for package in data["packages"]
        .as_array()
        .ok_or("No packages in Cargo metadata")?
    {
        let Some(name) = package["name"].as_str() else {
            continue;
        };
        if data["workspace_default_members"]
            .as_array()
            .is_none_or(|ids| ids.contains(&package["id"]))
        {
            default_members.push(name.to_owned());
        }
        if let Some(bin) = package["default_run"].as_str() {
            default_runs.insert(name.to_owned(), bin.to_owned());
        }
        for item in package["targets"].as_array().into_iter().flatten() {
            let Some(target) = item["name"].as_str() else {
                continue;
            };
            let kind = match item["kind"][0].as_str() {
                Some(k @ ("bin" | "example" | "test" | "bench")) => k,
                Some("lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro") => "lib",
                _ => continue,
            };
            targets.push(CargoTarget {
                package: name.into(),
                name: target.into(),
                kind: kind.into(),
            });
        }
    }
    targets.sort();
    targets.dedup();
    Ok(Metadata {
        targets,
        default_members,
        default_runs,
        directory: PathBuf::from(
            data["target_directory"]
                .as_str()
                .ok_or("Missing Cargo target directory")?,
        ),
    })
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, word)| {
        if word == flag {
            args.get(i + 1).map(String::as_str)
        } else {
            word.strip_prefix(flag)?.strip_prefix('=')
        }
    })
}

// Resolve only the requested target. The most recently written file may
// belong to a different workspace member, example, or build profile.
pub(super) fn executable(step: &Step, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let flags = &step.args;
    let data = metadata(&step.cwd, &step.program, flags, cancel)?;
    let package = flag_value(flags, "--package").or_else(|| flag_value(flags, "-p"));
    let example = flag_value(flags, "--example");
    let bin = flag_value(flags, "--bin");
    let kind = if example.is_some() { "example" } else { "bin" };
    let mut matches = data.targets.iter().filter(|t| {
        t.kind == kind
            && package.map_or_else(
                || data.default_members.contains(&t.package),
                |p| p == t.package,
            )
            && example
                .or(bin)
                .or_else(|| data.default_runs.get(&t.package).map(String::as_str))
                .is_none_or(|name| name == t.name)
    });
    let Some(target) = matches.next() else {
        return Err("No matching executable. Choose a binary or example in Build → Cargo Targets and Profiles.".into());
    };
    if matches.next().is_some() || (example.is_some() && bin.is_some()) {
        return Err(
            "Multiple executables. Choose one in Build → Cargo Targets and Profiles.".into(),
        );
    }
    let mut path = flag_value(flags, "--target-dir")
        .map(|dir| step.cwd.join(dir))
        .unwrap_or(data.directory);
    if let Some(triple) = flag_value(flags, "--target") {
        let name = Path::new(triple)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Invalid Cargo target")?;
        path.push(name.strip_suffix(".json").unwrap_or(name));
    }
    let profile = match flag_value(flags, "--profile") {
        Some("dev" | "test") => "debug",
        Some("bench") => "release",
        Some(custom) => custom,
        None if flags
            .iter()
            .any(|arg| matches!(arg.as_str(), "--release" | "-r")) =>
        {
            "release"
        }
        None => "debug",
    };
    path.push(profile);
    if kind == "example" {
        path.push("examples");
    }
    path.push(format!("{}{}", target.name, std::env::consts::EXE_SUFFIX));
    Ok(path)
}

// Only read literal paths. Never invoke a project script during detection.
pub fn script_directory(root: &Path) -> Option<String> {
    let file = root.join("build.sh");
    if !file.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(file)
        .ok()?
        .take(65536)
        .read_to_string(&mut text)
        .ok()?;
    let mut found = None;
    for line in text.replace("\\\n", " ").lines() {
        let Ok(parts) = words(line.trim()) else {
            continue;
        };
        let mut args = parts.as_slice();
        if args.first().is_some_and(|v| v == "export") {
            args = &args[1..];
        }
        let Some(first) = args.first() else { continue };
        let value = if first == "cargo"
            && args
                .get(1)
                .is_some_and(|v| matches!(v.as_str(), "build" | "run"))
        {
            flag_value(args, "--target-dir")
        } else {
            first.strip_prefix("CARGO_TARGET_DIR=")
        };
        let Some(value) = value else { continue };
        let value = ["$SCRIPT_DIR/", "${SCRIPT_DIR}/", "$PWD/", "${PWD}/", "./"]
            .iter()
            .find_map(|prefix| value.strip_prefix(prefix))
            .unwrap_or(value);
        if value.is_empty()
            || value.contains(['$', '`', ';', '|', '&', '~', '<', '>'])
            || value.starts_with('-')
        {
            return None;
        }
        if found.as_deref().is_some_and(|old| old != value) {
            return None;
        }
        found = Some(value.to_owned());
    }
    found
}

impl CargoOptions {
    pub fn apply(&self, plan: &mut BuildPlan, mode: Mode) -> Result<(), String> {
        let first = &plan.steps[0];
        let flags = &first.args;
        if mode == Mode::Run && (self.profile == Profile::Both || self.targets.len() > 1) {
            return Err("Choose one profile and executable to run.".into());
        }
        let mut base = first.clone();
        let explicit_dir = flag_value(flags, "--target-dir").is_some();
        if !self.directory.is_empty() && explicit_dir {
            return Err("Set the build folder in Cargo settings or --target-dir, not both.".into());
        }
        if !explicit_dir {
            let directory = if !self.directory.is_empty() {
                Some(self.directory.clone())
            } else {
                script_directory(&first.cwd)
            };
            if let Some(directory) = directory {
                base.args.extend(["--target-dir".into(), directory]);
            }
        }
        let explicit_profile = flags.iter().any(|s| {
            matches!(s.as_str(), "-r" | "--release" | "--profile") || s.starts_with("--profile=")
        });
        if self.profile != Profile::Debug && explicit_profile {
            return Err(
                "Remove --release or --profile from the command flags to use the profile selector."
                    .into(),
            );
        }
        let profiles: &[bool] = match self.profile {
            Profile::Debug => &[false],
            Profile::Release => &[true],
            Profile::Both => &[false, true],
        };
        let mut targets = self.targets.clone();
        targets.sort();
        targets.dedup();
        let mut steps = Vec::new();
        for release in profiles {
            let mut step = base.clone();
            if *release {
                step.args.push("--release".into());
            }
            if self.targets.is_empty() {
                steps.push(step);
                continue;
            }
            // Package switches and target switches apply to the entire invocation.
            // Keep packages separate so identically named targets do not collide.
            for group in targets.chunk_by(|a, b| a.package == b.package) {
                let mut selected = step.clone();
                selected
                    .args
                    .extend(["--package".into(), group[0].package.clone()]);
                for t in group {
                    if mode == Mode::Run && !t.runnable() {
                        return Err("Select a binary or example to run in Cargo settings.".into());
                    }
                    match t.kind.as_str() {
                        "lib" => selected.args.push("--lib".into()),
                        "bin" | "example" | "test" | "bench" => selected
                            .args
                            .extend([format!("--{}", t.kind), t.name.clone()]),
                        _ => return Err("Unknown Cargo target type.".into()),
                    }
                }
                steps.push(selected);
            }
        }
        plan.steps = steps;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_workspace_targets_and_builds_both_in_script_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |file: &str, contents: &str| std::fs::write(root.join(file), contents).unwrap();
        write(
            "Cargo.toml",
            "[workspace]\nmembers=['app','core']\nresolver='2'\n",
        );
        for name in ["app", "core"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\nname='demo-{name}'\nversion='0.1.0'\nedition='2021'\n"),
            );
        }
        write("core/src/lib.rs", "");
        write(
            "app/src/main.rs",
            r#"fn main(){println!("hello {}",std::env::args().nth(1).unwrap());}"#,
        );
        write("app/build.rs", "fn main() {}");
        write(
            "build.sh",
            "touch executed\ncargo build --release --target-dir Linux_target\n",
        );
        let metadata = discover(root).unwrap();
        assert_eq!(metadata.targets.len(), 2);
        let target = Target {
            root: root.into(),
            language: "Rust".into(),
            file: Some(root.join("app/src/main.rs")),
            key: "demo".into(),
        };
        let mut opts = CargoOptions {
            profile: Profile::Both,
            targets: metadata.targets,
            ..Default::default()
        };
        let (mut build, _) = target.plan(Mode::Build, &Default::default()).unwrap();
        assert_eq!(build.kind, "cargo");
        opts.apply(&mut build, Mode::Build).unwrap();
        assert_eq!(build.steps.len(), 4);
        for (i, step) in build.steps.iter().enumerate() {
            assert_eq!(step.args.iter().any(|s| s == "--release"), i >= 2);
            assert_eq!(flag_value(&step.args, "--target-dir"), Some("Linux_target"));
            assert_eq!(
                flag_value(&step.args, "--package"),
                Some(if i % 2 == 0 { "demo-app" } else { "demo-core" })
            );
        }
        assert!(!root.join("executed").exists());
        let build_result = execute(
            Mode::Build,
            build,
            vec![],
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |_| {},
        );
        assert_eq!(build_result.0, "Build succeeded", "{}", build_result.1);
        // The existing executable must still run when rebuilding would fail.
        write(
            "app/src/main.rs",
            "compile_error!(\"Run must not compile\");",
        );
        let (mut run, _) = target.plan(Mode::Run, &Default::default()).unwrap();
        opts.targets.retain(CargoTarget::runnable);
        assert!(opts.apply(&mut run, Mode::Run).is_err());
        opts.profile = Profile::Release;
        opts.apply(&mut run, Mode::Run).unwrap();
        assert_eq!(
            flag_value(&run.steps[0].args, "--target-dir"),
            Some("Linux_target")
        );
        assert_eq!(flag_value(&run.steps[0].args, "--bin"), Some("demo-app"));
        assert_eq!(
            run.steps[0]
                .args
                .iter()
                .filter(|s| *s == "--release")
                .count(),
            1
        );
        let mut live = String::new();
        let result = execute(
            Mode::Run,
            run,
            vec!["from Umbra".into()],
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |s| live.push_str(s),
        );
        assert_eq!(result.0, "Run succeeded", "{}", result.1);
        assert!(live.contains("hello from Umbra"));
        assert!(live.contains("Linux_target/release/demo-app"), "{live}");
        assert!(!live.contains("cargo run"));
        assert!(!root.join("target").exists());
        assert!(!root.join("executed").exists());
    }

    #[test]
    fn run_uses_exact_profile_and_example_and_never_builds_a_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/bin")).unwrap();
        std::fs::create_dir_all(root.join("examples")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\ndefault-run='client'",
        )
        .unwrap();
        for path in [
            "src/bin/client.rs",
            "src/bin/server.rs",
            "examples/hello.rs",
        ] {
            std::fs::write(root.join(path), "fn main(){}").unwrap();
        }
        let target = Target {
            root: root.into(),
            language: "Rust".into(),
            key: "demo".into(),
            file: None,
        };
        let cancel = AtomicBool::new(false);
        let mut options = CargoOptions {
            directory: "custom output".into(),
            ..Default::default()
        };
        let (mut run, _) = target.plan(Mode::Run, &Options::default()).unwrap();
        options.apply(&mut run, Mode::Run).unwrap();
        assert_eq!(
            executable(&run.steps[0], &cancel).unwrap(),
            root.join("custom output/debug/client")
        );
        options.profile = Profile::Release;
        options.targets.push(CargoTarget {
            package: "demo".into(),
            kind: "example".into(),
            name: "hello".into(),
        });
        let (mut run, _) = target.plan(Mode::Run, &Options::default()).unwrap();
        options.apply(&mut run, Mode::Run).unwrap();
        let (status, out) = execute(Mode::Run, run, vec![], &cancel, &mut |_| {}, &mut |_| {});
        assert_eq!(status, "Run failed");
        assert!(
            out.contains("custom output/release/examples/hello"),
            "{out}"
        );
        assert!(!root.join("custom output").exists());
        assert!(!root.join("target").exists());
        let custom = Options {
            build: "cargo build --bin server --release --target-dir 'other dir'".into(),
            ..Default::default()
        };
        let (mut run, _) = target.plan(Mode::Run, &custom).unwrap();
        CargoOptions::default().apply(&mut run, Mode::Run).unwrap();
        assert_eq!(
            executable(&run.steps[0], &cancel).unwrap(),
            root.join("other dir/release/server")
        );
    }

    #[test]
    fn only_infers_unambiguous_literal_build_directories() {
        let dir = tempfile::tempdir().unwrap();
        for (script, expected) in [
            (
                "export CARGO_TARGET_DIR=\"$SCRIPT_DIR/Linux target\"",
                Some("Linux target"),
            ),
            (
                "cargo build --target-dir=one\ncargo run --target-dir two",
                None,
            ),
            ("cargo build --target-dir $UNKNOWN", None),
            ("# cargo build --target-dir elsewhere", None),
        ] {
            std::fs::write(dir.path().join("build.sh"), script).unwrap();
            assert_eq!(script_directory(dir.path()).as_deref(), expected);
        }
    }
}
