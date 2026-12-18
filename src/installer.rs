//! Self-contained, verified bootstrap. No Python, curl, git or Docker image is
//! required before the plugin starts. Hermes PM owns the Python/Node runtime.
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

pub const REV: &str = "bfc3c81caa2837c53baa6930c3c9a458b1c0acc0";
const SOURCE_SHA: &str = "41e366fd7c6e271b73d0192f5bd4a54dadf8c37b25f5b671499c4fbefba2f413";
const SOURCE_URL: &str = "https://codeload.github.com/NousResearch/hermes-agent/tar.gz/bfc3c81caa2837c53baa6930c3c9a458b1c0acc0";
const MAX_SOURCE: u64 = 512 * 1024 * 1024;
const MAX_UV: u64 = 100 * 1024 * 1024;
/// The browser-hosted Hermes Desktop (the Webapp) the gateway serves to the POM screen.
const WEBAPP_INDEX: &str = "apps/desktop/dist-webapp/index.html";
/// What `.installed` holds once this source is installed with every package
/// the plugin asks Hermes PM for (cua-driver since computer use came in).
fn install_stamp() -> String {
    format!("{SOURCE_SHA} cua-driver")
}

#[derive(Clone, Copy)]
struct Artifact {
    url: &'static str,
    sha: &'static str,
    zipped: bool,
}
fn uv_artifact() -> Result<Artifact, String> {
    let target = (std::env::consts::OS, std::env::consts::ARCH);
    let (url, sha, zipped) = match target {
        ("linux", "x86_64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-x86_64-unknown-linux-gnu.tar.gz", "f68d291c75783122dad58ab77def0e13f3233f358731db5d6d7e8715603b928f", false),
        ("linux", "aarch64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-aarch64-unknown-linux-gnu.tar.gz", "4bb69cf95ed13f23713bb7bc09f241896ea0c75b7c557e615a20604b82f9c403", false),
        ("macos", "aarch64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-aarch64-apple-darwin.tar.gz", "743f85035a1996ecb350659e01cd9faea9709829be09b1b4b03c73eaf3c9cd73", false),
        ("macos", "x86_64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-x86_64-apple-darwin.tar.gz", "b0f52b0e3945b4107d89024ea38e625683011fbfc05a0d98f9fa2d6dcee28c66", false),
        ("windows", "x86_64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-x86_64-pc-windows-msvc.zip", "a38b8d1902b7cfbc76b423ba1bb456f623f42064cdc72628b6075b89afd1019a", true),
        ("windows", "aarch64") => ("https://github.com/astral-sh/uv/releases/download/0.13.5/uv-aarch64-pc-windows-msvc.zip", "09f47edf90726084a70f9426f6e3ca4f46e9bf7cbf23b1716ec64d60b055fae3", true),
        _ => return Err("Hermes PM does not support this operating system/architecture".into()),
    };
    Ok(Artifact { url, sha, zipped })
}

/// The stages of a fresh install, in order, as the screen reports them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Source,
    Uv,
    Python,
    Packages,
    Dashboard,
    /// The Bot Desktop, installed on Linux only.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Desktop,
    Connect,
}

impl Step {
    pub fn code(self) -> &'static str {
        match self {
            Step::Source => "source",
            Step::Uv => "uv",
            Step::Python => "python",
            Step::Packages => "packages",
            Step::Dashboard => "dashboard",
            Step::Desktop => "desktop",
            Step::Connect => "connect",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum InstallMode {
    /// Nothing installed yet.
    Fresh,
    /// Installed from another pinned source, or not finished: install again.
    Update,
    /// The pinned source is installed; starting only checks it.
    Installed,
}

pub fn install_mode(base: &Path) -> InstallMode {
    if !base.join(".installed").exists() {
        InstallMode::Fresh
    } else if source_installed(base) && !desktop_needed(base) {
        InstallMode::Installed
    } else {
        InstallMode::Update
    }
}

/// The pinned source is installed and its Webapp built.
fn source_installed(base: &Path) -> bool {
    fs::read_to_string(base.join(".installed")).is_ok_and(|stamp| stamp == install_stamp())
        && base.join("source").join(WEBAPP_INDEX).is_file()
}

/// Whether this host should get Hermes's Bot Desktop and has not got it yet.
fn desktop_needed(base: &Path) -> bool {
    #[cfg(target_os = "linux")]
    return crate::desktop::needed(base);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = base;
        false
    }
}

/// One line in `install.log`, for what Hermes can run without.
fn log_line(base: &Path, line: &str) {
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(base.join("install.log"))
        .and_then(|mut log| writeln!(log, "{line}"));
}

/// Install the Bot Desktop (Linux). Hermes runs without it, so a failure is
/// only logged, and the next start tries again.
fn ensure_desktop(
    base: &Path,
    run: &mut dyn FnMut(Command) -> Result<(), String>,
    report: &mut dyn FnMut(Step, Option<f64>),
) {
    #[cfg(target_os = "linux")]
    if crate::desktop::needed(base) {
        report(Step::Desktop, Some(0.0));
        if let Err(error) =
            crate::desktop::ensure(base, &mut |done| report(Step::Desktop, Some(done)), run)
        {
            log_line(
                base,
                &format!("Hermes screen (Bot Desktop) not installed: {error}"),
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (base, run, report);
}

pub(crate) fn download(
    url: &str,
    target: &Path,
    sha: &str,
    max: u64,
    progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    if target.is_file() && hash_file(target).is_ok_and(|hash| hash == sha) {
        return Ok(());
    }
    let part = target.with_extension("download");
    let response = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .redirects(5)
        .build()
        .get(url)
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(code, _) => {
                format!("Verified runtime download failed (HTTP {code})")
            }
            ureq::Error::Transport(transport) => format!(
                "Verified runtime download failed ({:?}); check network access",
                transport.kind()
            ),
        })?;
    let total = response
        .header("Content-Length")
        .and_then(|length| length.parse::<u64>().ok())
        .filter(|length| *length > 0)
        .unwrap_or(max);
    let mut reader = response.into_reader();
    let mut out = fs::File::create(&part).map_err(|_| "Cannot write runtime download")?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut bytes = [0u8; 256 * 1024];
    let result = (|| -> Result<(), String> {
        loop {
            let read = reader
                .read(&mut bytes)
                .map_err(|_| "Runtime download interrupted")?;
            if read == 0 {
                break;
            }
            size += read as u64;
            if size > max {
                return Err("Runtime download exceeds size limit".into());
            }
            out.write_all(&bytes[..read])
                .map_err(|_| "Cannot write runtime download")?;
            hash.update(&bytes[..read]);
            progress((size as f64 / total as f64).min(1.0));
        }
        out.sync_all()
            .map_err(|_| "Cannot commit runtime download")?;
        if format!("{:x}", hash.finalize()) != sha {
            return Err("Runtime download checksum mismatch".into());
        }
        // Windows does not replace an existing destination with rename.
        if target.exists() {
            fs::remove_file(target).map_err(|_| "Cannot replace invalid runtime download")?;
        }
        fs::rename(&part, target).map_err(|_| "Cannot publish runtime download".to_owned())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}
fn hash_file(path: &Path) -> Result<String, io::Error> {
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}
fn safe_file(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|p| matches!(p, Component::Normal(_)))
}
fn extract_source(archive: &Path, base: &Path) -> Result<PathBuf, String> {
    let source = base.join("source");
    // `.verified` names the pinned archive this plugin extracted there.
    let verified = fs::read_to_string(source.join(".verified")).ok();
    if verified.as_deref() == Some(SOURCE_SHA) && source.join("pm/lock.json").is_file() {
        return Ok(source);
    }
    let stage = base.join("source.partial");
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir(&stage).map_err(|_| "Cannot prepare Hermes source")?;
    let root = format!("hermes-agent-{REV}/");
    let file = fs::File::open(archive).map_err(|_| "Cannot open verified Hermes archive")?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    for entry in tar.entries().map_err(|_| "Invalid Hermes archive")? {
        let mut entry = entry.map_err(|_| "Invalid Hermes archive member")?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|_| "Invalid Hermes archive path")?
            .into_owned();
        if path == Path::new(root.trim_end_matches('/')) && entry.header().entry_type().is_dir() {
            continue;
        }
        let relative = path
            .strip_prefix(&root)
            .map_err(|_| format!("Unexpected Hermes archive path: {}", path.display()))?;
        if !safe_file(relative) {
            return Err("Unsafe Hermes archive path".into());
        }
        let dest = stage.join(relative);
        if kind.is_dir() {
            fs::create_dir_all(dest).map_err(|_| "Cannot create Hermes directory")?;
        } else if kind.is_file() {
            fs::create_dir_all(dest.parent().ok_or("Invalid Hermes path")?)
                .map_err(|_| "Cannot create Hermes directory")?;
            let mut out = fs::File::create(&dest).map_err(|_| "Cannot write Hermes source")?;
            io::copy(&mut entry, &mut out).map_err(|_| "Cannot extract Hermes source")?;
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dest, fs::Permissions::from_mode(mode & 0o755))
                    .map_err(|_| "Cannot set Hermes file permissions")?;
            }
        } else {
            return Err("Hermes archive contains unsupported file type".into());
        }
    }
    if !stage.join("pm/lock.json").is_file() || !stage.join("hermes_cli/main.py").is_file() {
        return Err("Verified Hermes source is incomplete".into());
    }
    fs::write(stage.join(".verified"), SOURCE_SHA).map_err(|_| "Cannot mark Hermes source")?;
    let previous = base.join("source.previous");
    if source.exists() {
        // Never overwrite a checkout this plugin did not extract. One it verified
        // from another pin holds no user data (that lives in HERMES_HOME): an
        // update replaces it.
        if verified.is_none() {
            return Err(
                "Hermes source already exists without a verified install; move it aside to retry"
                    .into(),
            );
        }
        let _ = fs::remove_dir_all(&previous);
        fs::rename(&source, &previous)
            .map_err(|_| "Cannot move the previous Hermes source aside")?;
    }
    fs::rename(&stage, &source).map_err(|_| "Cannot publish Hermes source")?;
    let _ = fs::remove_dir_all(&previous);
    Ok(source)
}

fn extract_uv(archive: &Path, base: &Path, artifact: Artifact) -> Result<PathBuf, String> {
    let target = base.join(if cfg!(windows) { "uv.exe" } else { "uv" });
    let marker = base.join("uv.sha256");
    if target.is_file()
        && hash_file(&target).is_ok_and(|digest| {
            fs::read_to_string(&marker).ok().as_deref() == Some(digest.as_str())
        })
    {
        return Ok(target);
    }
    let stage = base.join("uv.partial");
    if artifact.zipped {
        let file = fs::File::open(archive).map_err(|_| "Cannot read uv archive")?;
        let mut zip = zip::ZipArchive::new(file).map_err(|_| "Invalid uv zip")?;
        let mut uv = zip.by_name("uv.exe").map_err(|_| "uv executable missing")?;
        let mut out = fs::File::create(&stage).map_err(|_| "Cannot write uv")?;
        io::copy(&mut uv, &mut out).map_err(|_| "Cannot extract uv")?;
    } else {
        let file = fs::File::open(archive).map_err(|_| "Cannot read uv archive")?;
        let mut tar = tar::Archive::new(GzDecoder::new(file));
        let mut found = false;
        for entry in tar.entries().map_err(|_| "Invalid uv archive")? {
            let mut entry = entry.map_err(|_| "Invalid uv archive member")?;
            let path = entry.path().map_err(|_| "Invalid uv path")?;
            if path.file_name().is_some_and(|name| name == "uv")
                && entry.header().entry_type().is_file()
            {
                let mut out = fs::File::create(&stage).map_err(|_| "Cannot write uv")?;
                io::copy(&mut entry, &mut out).map_err(|_| "Cannot extract uv")?;
                found = true;
                break;
            }
        }
        if !found {
            return Err("uv executable missing".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))
                .map_err(|_| "Cannot execute uv")?;
        }
    }
    if target.exists() {
        fs::remove_file(&target).map_err(|_| "Cannot replace uv")?;
    }
    fs::rename(&stage, &target).map_err(|_| "Cannot publish uv")?;
    fs::write(
        marker,
        hash_file(&target).map_err(|_| "Cannot verify uv executable")?,
    )
    .map_err(|_| "Cannot mark uv extraction")?;
    Ok(target)
}

fn environment(cmd: &mut Command, base: &Path, home: &Path, source: &Path) {
    let boot = base.join("bootstrap");
    cmd.current_dir(source)
        .env("HERMES_HOME", home)
        .env("HERMES_RUNTIME_DIR", base.join("tools"))
        .env("UV_PYTHON_INSTALL_DIR", boot.join("pythons"))
        .env("UV_CACHE_DIR", boot.join("cache"))
        .env("UV_NO_CONFIG", "1")
        .env("UV_NO_PROJECT", "1")
        .env("PYTHONPATH", source)
        .env("CI", "1");
    #[cfg(unix)]
    {
        cmd.env("HOME", home);
    }
    #[cfg(windows)]
    {
        cmd.env("USERPROFILE", home);
    }
}
fn seed_config(home: &Path, source: &Path) -> Result<(), String> {
    // Mirror the official installer's config stage without ever replacing
    // the model credentials configured by the plugin or a user's edits.
    for (sample, name) in [
        (".env.example", ".env"),
        ("cli-config.yaml.example", "config.yaml"),
    ] {
        let target = home.join(name);
        let output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target);
        let mut output = match output {
            Ok(output) => output,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("Cannot initialize Hermes settings".into()),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output
                .set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| "Cannot protect Hermes settings")?;
        }
        io::copy(
            &mut fs::File::open(source.join(sample))
                .map_err(|_| "Hermes configuration template missing")?,
            &mut output,
        )
        .map_err(|_| "Cannot initialize Hermes settings")?;
    }
    Ok(())
}
fn find_python(base: &Path) -> Result<PathBuf, String> {
    let root = base.join("bootstrap/pythons");
    for entry in fs::read_dir(root)
        .map_err(|_| "Managed Python was not installed")?
        .flatten()
    {
        let dir = entry.path();
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("cpython-3.14.9-")
        {
            continue;
        }
        let path = if cfg!(windows) {
            dir.join("python.exe")
        } else {
            dir.join("bin/python3.14")
        };
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("Managed Python executable missing".into())
}

/// Build the Webapp renderer with Hermes's own builder. The gateway rewrites its
/// asset URLs and base path for POM's `X-Forwarded-Prefix` at request time, so the
/// upstream bundle is served unchanged.
fn ensure_webapp(
    base: &Path,
    home: &Path,
    python: &Path,
    source: &Path,
    run: &mut impl FnMut(Command) -> Result<(), String>,
) -> Result<(), String> {
    if source.join(WEBAPP_INDEX).is_file() {
        return Ok(());
    }
    let mut web = Command::new(python);
    web.args(["-c", "from pathlib import Path; from pm.environments import activate_dependencies; root=Path.cwd(); activate_dependencies(root); from hermes_cli.webapp import prepare_webapp_renderer; prepare_webapp_renderer(root, explicit=True)"]);
    environment(&mut web, base, home, source);
    run(web)?;
    if !source.join(WEBAPP_INDEX).is_file() {
        return Err("Hermes Webapp was not built; see install.log".into());
    }
    Ok(())
}

/// Register a named POM provider with Hermes's own configuration API. The
/// gateway key travels only in the child's environment, never argv or IPC.
pub fn register_pom(
    base: &Path,
    home: &Path,
    python: &Path,
    url: &str,
    key: &str,
    mcp: Option<&crate::context::Mcp>,
    mut run: impl FnMut(Command) -> Result<(), String>,
) -> Result<(), String> {
    let script = base.join("pom_provider.py");
    fs::write(&script, include_str!("../pom_provider.py"))
        .map_err(|_| "Cannot prepare POM model integration")?;
    let source = base.join("source");
    let mut command = Command::new(python);
    command.arg(script).arg(url).env("POM_GATEWAY_KEY", key);
    // POM's /mcp, so Hermes's agents see POM's and the other plugins' tools.
    if let Some(mcp) = mcp {
        command.arg(&mcp.url).env("POM_MCP_SECRET", &mcp.api_key);
    }
    environment(&mut command, base, home, &source);
    run(command)
}

/// `run` owns children so a plugin-host shutdown can stop installation.
/// `report` hears each step as it starts and, for the downloads, the fraction done.
pub fn ensure(
    base: &Path,
    home: &Path,
    mut run: impl FnMut(Command) -> Result<(), String>,
    mut report: impl FnMut(Step, Option<f64>),
) -> Result<PathBuf, String> {
    let source = base.join("source");
    let marker = base.join(".installed");
    if source_installed(base) {
        let python = find_python(base)?;
        ensure_webapp(base, home, &python, &source, &mut run)?;
        ensure_desktop(base, &mut run, &mut report);
        return Ok(python);
    }
    let source_archive = base.join("source.tar.gz");
    report(Step::Source, Some(0.0));
    download(
        SOURCE_URL,
        &source_archive,
        SOURCE_SHA,
        MAX_SOURCE,
        &mut |done| report(Step::Source, Some(done)),
    )?;
    let source = extract_source(&source_archive, base)?;
    let uv_artifact = uv_artifact()?;
    let boot = base.join("bootstrap");
    fs::create_dir_all(&boot).map_err(|_| "Cannot prepare managed runtime")?;
    let uv_archive = boot.join(if uv_artifact.zipped {
        "uv.zip"
    } else {
        "uv.tar.gz"
    });
    report(Step::Uv, Some(0.0));
    download(
        uv_artifact.url,
        &uv_archive,
        uv_artifact.sha,
        MAX_UV,
        &mut |done| report(Step::Uv, Some(done)),
    )?;
    let uv = extract_uv(&uv_archive, &boot, uv_artifact)?;
    let mut python_install = Command::new(&uv);
    python_install.args(["python", "install", "--no-bin", "--no-registry", "3.14.9"]);
    environment(&mut python_install, base, home, &source);
    report(Step::Python, None);
    run(python_install)?;
    let python = find_python(base)?;
    let mut pm = Command::new(&python);
    pm.args(["-m", "pm.cli", "install", "--without", "chromium"]);
    environment(&mut pm, base, home, &source);
    report(Step::Packages, None);
    run(pm)?;
    // Computer use: cua-driver drives the real screen on macOS and Windows and
    // the Bot Desktop on Linux. Earlier installs declined it (`--without`),
    // which Hermes PM remembers; naming it opts back in. Hermes runs without it.
    let mut cua = Command::new(&python);
    cua.args(["-m", "pm.cli", "install", "cua-driver"]);
    environment(&mut cua, base, home, &source);
    if let Err(error) = run(cua) {
        log_line(
            base,
            &format!("Hermes computer use (cua-driver) not installed: {error}"),
        );
    }
    seed_config(home, &source)?;
    // The upstream installer's own completion tail builds the TUI and web
    // dashboard, syncs skills, migrates config and writes its source stamp;
    // the Webapp the plugin serves is built after it.
    let mut completion = Command::new(&python);
    completion
        .args([
            "-I",
            "-B",
            "-X",
            "utf8",
            "hermes_cli/source_completion.py",
            "--source",
        ])
        .arg(&source);
    environment(&mut completion, base, home, &source);
    report(Step::Dashboard, None);
    run(completion)?;
    ensure_webapp(base, home, &python, &source, &mut run)?;
    fs::write(marker, install_stamp()).map_err(|_| "Cannot mark Hermes installation")?;
    ensure_desktop(base, &mut run, &mut report);
    let _ = fs::remove_file(source_archive);
    Ok(python)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_mode_tells_fresh_update_and_installed_apart() {
        let base = std::env::temp_dir().join(format!("pom-hermes-mode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("source/apps/desktop/dist-webapp")).unwrap();
        assert_eq!(install_mode(&base), InstallMode::Fresh);
        fs::write(base.join(".installed"), "another-sha").unwrap();
        assert_eq!(install_mode(&base), InstallMode::Update);
        fs::write(base.join(".installed"), SOURCE_SHA).unwrap();
        fs::write(base.join("source").join(WEBAPP_INDEX), "<html>").unwrap();
        assert_eq!(
            install_mode(&base),
            InstallMode::Update,
            "installed before cua-driver"
        );
        fs::remove_file(base.join("source").join(WEBAPP_INDEX)).unwrap();
        fs::write(base.join(".installed"), install_stamp()).unwrap();
        assert_eq!(
            install_mode(&base),
            InstallMode::Update,
            "no Webapp build yet"
        );
        fs::write(base.join("source").join(WEBAPP_INDEX), "<html>").unwrap();
        // A Linux host that can run the Bot Desktop updates until it has it.
        let expected = if desktop_needed(&base) {
            InstallMode::Update
        } else {
            InstallMode::Installed
        };
        assert_eq!(install_mode(&base), expected);
        fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    #[ignore = "downloads and installs the pinned Hermes runtime (several gigabytes)"]
    fn installs_without_system_python_git_or_curl() {
        let base = std::env::temp_dir().join("pom-hermes-standalone-e2e-no-tools");
        let home = base.join("user-data");
        fs::create_dir_all(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let blocked = base.join("blocked-bin");
            fs::create_dir_all(&blocked).unwrap();
            for program in ["python3", "python", "git", "curl", "node", "npm"] {
                let path = blocked.join(program);
                fs::write(
                    &path,
                    "#!/bin/sh\necho forbidden-system-program >&2\nexit 42\n",
                )
                .unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let python = ensure(
            &base,
            &home,
            |mut command| {
                #[cfg(unix)]
                command.env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", base.join("blocked-bin").display()),
                );
                let status = command.status().map_err(|e| e.to_string())?;
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("installer exited: {status}"))
                }
            },
            |_, _| {},
        )
        .unwrap();
        assert!(python.is_file());
        assert!(base.join("source").join(WEBAPP_INDEX).is_file());
        // The Bot Desktop, as Hermes itself sees it: its own screen CLI finds
        // every program it needs and starts the screen, without root.
        #[cfg(target_os = "linux")]
        if crate::desktop::host().is_some() {
            assert!(
                !desktop_needed(&base),
                "Bot Desktop missing; see install.log"
            );
            let source = base.join("source");
            let screen = |action: &str| {
                let mut command = Command::new(&python);
                command.args(["-m", "hermes_cli.main", "computer-use", "screen", action]);
                if action == "status" {
                    command.arg("--json");
                }
                environment(&mut command, &base, &home, &source);
                command
                    .env("HERMES_HOME", &home)
                    .env("PYTHONPATH", &source)
                    .env(
                        "PATH",
                        format!(
                            "{}:{}:/usr/bin:/bin",
                            base.join("desktop/bin").display(),
                            base.join("blocked-bin").display()
                        ),
                    );
                let output = command.output().unwrap();
                eprintln!(
                    "screen {action}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8_lossy(&output.stdout).into_owned()
            };
            let status = screen("status");
            let status: serde_json::Value =
                serde_json::from_str(&status[status.find('{').unwrap()..]).unwrap();
            assert_eq!(status["missing"], serde_json::json!([]), "{status}");
            assert_eq!(status["installed"], true, "{status}");
            screen("start");
            let running: serde_json::Value = {
                let text = screen("status");
                serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap()
            };
            screen("stop");
            assert_eq!(running["running"], true, "{running}");
        }
        let run_step = |mut command: Command| -> Result<(), String> {
            #[cfg(unix)]
            command.env(
                "PATH",
                format!("{}:/usr/bin:/bin", base.join("blocked-bin").display()),
            );
            let status = command.status().map_err(|e| e.to_string())?;
            if status.success() {
                Ok(())
            } else {
                Err(format!("installer exited: {status}"))
            }
        };
        // POM models: register the named provider with Hermes's own config
        // API. The gateway is unreachable in this sandbox, so the provider is
        // registered without a cached model list and the key stays in .env.
        register_pom(
            &base,
            &home,
            &python,
            "http://127.0.0.1:65432/v1",
            "sk-pom-e2e-fake",
            Some(&crate::context::Mcp {
                url: "http://127.0.0.1:65432/mcp".into(),
                api_key: "sk-plugin-tools-e2e-fake".into(),
            }),
            run_step,
        )
        .unwrap();
        let env_text = fs::read_to_string(home.join(".env")).unwrap();
        assert!(env_text.contains("POM_API_KEY=sk-pom-e2e-fake"));
        assert!(!env_text.contains("OPENAI_API_KEY=sk-pom-e2e-fake"));
        let config = fs::read_to_string(home.join("config.yaml")).unwrap();
        assert!(config.contains("pom:"));
        assert!(config.contains("base_url: http://127.0.0.1:65432/v1"));
        assert!(config.contains("key_env: POM_API_KEY"));
        let log = fs::File::create(base.join("bridge-test.log")).unwrap();
        let mut bridge = Command::new(&python)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime.py"))
            .args([
                "serve",
                base.to_str().unwrap(),
                home.to_str().unwrap(),
                home.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut line = String::new();
        use std::io::BufRead;
        io::BufReader::new(bridge.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let ready: serde_json::Value = serde_json::from_str(&line)
            .expect("Hermes did not start; see bridge-test.log and gateway.log");
        let port = ready["port"].as_u64().unwrap();
        let token = ready["token"].as_str().unwrap();
        let agent = ureq::AgentBuilder::new()
            .timeout_read(Duration::from_secs(15))
            .build();
        for path in ["/", "/api/status"] {
            let url = format!("http://127.0.0.1:{port}{path}");
            let response = agent
                .get(&url)
                .set("x-pom-plugin-token", token)
                .set("accept", "text/html")
                .call()
                .unwrap();
            assert_eq!(response.status(), 200);
            let csp = response
                .header("content-security-policy")
                .unwrap_or_default()
                .to_owned();
            let body = response.into_string().unwrap();
            assert!(!body.is_empty());
            if path == "/" {
                // The Webapp, framed by POM and signed in with the bridge's placeholder.
                assert!(body.contains("__HERMES_UI_SURFACE__=\"webapp\""), "{body}");
                assert!(body.contains("hermes.webapp.session.v1"), "{body}");
                assert!(
                    body.contains("__HERMES_BASE_PATH__=\"/api/ui/plugins/hermes/proxy\""),
                    "{body}"
                );
                assert!(csp.contains("frame-ancestors 'self'"), "{csp}");
            }
        }
        // Without POM's per-launch token the bridge refuses.
        let direct = agent
            .get(&format!("http://127.0.0.1:{port}/api/status"))
            .call();
        assert!(matches!(direct, Err(ureq::Error::Status(401, _))));
        // POM's MCP tools drive the Hermes API server the bridge enabled.
        use serde_json::{json, Value};
        let api_port = ready["api"]["port"].as_u64().unwrap() as u16;
        let api_key = ready["api"]["key"].as_str().unwrap().to_owned();
        let tool = |name: &str, arguments: Value| -> (u16, Value) {
            let (method, path, body) = crate::tools::route(name, &arguments).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                // The API server connects shortly after the Webapp is up.
                match crate::tools::http(api_port, &api_key, method, &path, body.as_ref()) {
                    Ok((status, text)) => {
                        return (status, serde_json::from_str(&text).unwrap_or(json!(text)))
                    }
                    Err(error) if std::time::Instant::now() > deadline => panic!("{error}"),
                    Err(_) => std::thread::sleep(Duration::from_secs(1)),
                }
            }
        };
        let (status, chats) = tool("list_chats", json!({}));
        assert_eq!(status, 200, "{chats}");
        let (status, models) = tool("list_models", json!({}));
        assert_eq!(status, 200, "{models}");
        let (status, admitted) = tool("send_message", json!({"text": "Reply with the word pong."}));
        assert!(status < 400, "{admitted}");
        let run_id = admitted["run_id"].as_str().unwrap().to_owned();
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let record = loop {
            let (status, record) = tool("read_run", json!({"run_id": run_id}));
            assert_eq!(status, 200, "{record}");
            if let Some(event) = crate::tools::event_for(&run_id, &record) {
                if event.0 != "run.needs_approval" {
                    break record;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "run did not end: {record}"
            );
            std::thread::sleep(Duration::from_secs(2));
        };
        // No model answers in this sandbox: the run still ends, in its own chat.
        eprintln!("run ended: {record}");
        assert!(
            record["session_id"].as_str().is_some_and(|s| !s.is_empty()),
            "{record}"
        );
        let chat = record["session_id"].as_str().unwrap();
        let (status, messages) = tool("read_chat", json!({"chat": chat}));
        assert_eq!(status, 200, "{messages}");
        drop(bridge.stdin.take());
        assert!(bridge.wait().unwrap().success());
    }

    #[test]
    fn defaults_do_not_replace_existing_settings() {
        let base = std::env::temp_dir().join(format!("hermes-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("source");
        let home = base.join("home");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(source.join(".env.example"), "DEFAULT=1").unwrap();
        fs::write(source.join("cli-config.yaml.example"), "default: true").unwrap();
        fs::write(home.join(".env"), "SECRET=existing").unwrap();
        seed_config(&home, &source).unwrap();
        seed_config(&home, &source).unwrap();
        assert_eq!(
            fs::read_to_string(home.join(".env")).unwrap(),
            "SECRET=existing"
        );
        assert_eq!(
            fs::read_to_string(home.join("config.yaml")).unwrap(),
            "default: true"
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn update_replaces_an_older_verified_source_only() {
        let base = std::env::temp_dir().join(format!("hermes-source-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let archive = base.join("source.tar.gz");
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            fs::File::create(&archive).unwrap(),
            flate2::Compression::fast(),
        ));
        for name in ["pm/lock.json", "hermes_cli/main.py"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(
                &mut header,
                format!("hermes-agent-{REV}/{name}"),
                &b"{}"[..],
            )
            .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        let source = base.join("source");
        fs::create_dir_all(source.join("pm")).unwrap();
        fs::write(source.join("pm/lock.json"), "old").unwrap();
        assert!(
            extract_source(&archive, &base).is_err(),
            "unverified checkout"
        );
        fs::write(source.join(".verified"), "another-sha").unwrap();
        extract_source(&archive, &base).unwrap();
        assert_eq!(
            fs::read_to_string(source.join("pm/lock.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            fs::read_to_string(source.join(".verified")).unwrap(),
            SOURCE_SHA
        );
        assert!(!base.join("source.previous").exists());
        // The current pin is reused as it is.
        fs::write(source.join("marker"), "kept").unwrap();
        extract_source(&archive, &base).unwrap();
        assert!(source.join("marker").is_file());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn pins_are_complete_and_paths_are_confined() {
        let artifact = uv_artifact().unwrap();
        assert_eq!(artifact.sha.len(), 64);
        assert_eq!(SOURCE_SHA.len(), 64);
        assert!(safe_file(Path::new("pm/lock.json")));
        assert!(!safe_file(Path::new("../private")));
        assert!(!safe_file(Path::new("/private")));
        assert!(!safe_file(Path::new("")));
    }
}
