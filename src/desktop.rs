//! Hermes's Bot Desktop (Linux) without root.
//!
//! Hermes's `computer_use` drives a headless Xfce desktop served by TigerVNC
//! (`bots/desktop`), and upstream installs it with `sudo apt-get`
//! (`bots/desktop/runtime.py` `PACKAGES["apt"]`). POM has neither root nor
//! `/usr` to write, so the plugin installs the same Ubuntu 24.04 packages,
//! pinned with their SHA-256 in `desktop.lock` (`scripts/pin-desktop.py`),
//! into `hermes/desktop/root` and runs them from there with the host's glibc
//! loader (`ld.so --library-path`: the libraries reach only these processes,
//! never Hermes or the programs it starts from a terminal).
//!
//! What a package expects under `/usr` is pointed at the copy: environment
//! variables for GTK, GLib, fontconfig, libX11 and D-Bus (`env`); wrappers
//! for the binaries (`tools/`, and on `PATH` those of `bin/`); a D-Bus session
//! configuration and services that start the copies; and, where a binary has
//! a directory compiled in with no override, a same-length patch of that one
//! string in the copy (`PATCHES`): Xvnc runs `xkbcomp` from `.` (its wrapper
//! starts in `xkb/`), and the panel and xfwm4 read their plugins and data
//! through `/proc/self/fd/<n>`, a descriptor their wrappers open on the copy.
//! Maintainer scripts never run; the caches they would build are built here.

use crate::installer::download;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const LOCK: &str = include_str!("desktop.lock");
/// Bumped when what is built from the same packages changes.
const LAYOUT: &str = "1";
const AMD64_MIRROR: &str = "https://snapshot.ubuntu.com/ubuntu/20261215T000000Z";
const ARM64_MIRROR: &str = "https://ports.ubuntu.com/ubuntu-ports";
/// Launchpad keeps every published file, also once a mirror dropped it.
const ARCHIVE: &str = "https://launchpad.net/ubuntu/+archive/primary/+files";
const MAX_DEB: u64 = 64 * 1024 * 1024;
/// The packages are built against Ubuntu 24.04's glibc.
const GLIBC: (u32, u32) = (2, 39);

/// The host this desktop can run on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Host {
    arch: &'static str,
    triplet: &'static str,
    loader: &'static str,
}

/// `None` when the packages cannot run here: another architecture, or a
/// glibc older than Ubuntu 24.04's.
pub fn host() -> Option<Host> {
    let host = match std::env::consts::ARCH {
        "x86_64" => Host {
            arch: "amd64",
            triplet: "x86_64-linux-gnu",
            loader: "/lib64/ld-linux-x86-64.so.2",
        },
        "aarch64" => Host {
            arch: "arm64",
            triplet: "aarch64-linux-gnu",
            loader: "/lib/ld-linux-aarch64.so.1",
        },
        _ => return None,
    };
    (Path::new(host.loader).exists() && glibc().is_some_and(|version| version >= GLIBC))
        .then_some(host)
}

#[cfg(target_env = "gnu")]
fn glibc() -> Option<(u32, u32)> {
    // SAFETY: glibc returns a static NUL-terminated string.
    let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
    parse_version(version.to_str().ok()?)
}

#[cfg(not(target_env = "gnu"))]
fn glibc() -> Option<(u32, u32)> {
    None
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

struct Package<'a> {
    name: &'a str,
    pool: &'a str,
    size: u64,
    sha: &'a str,
}

fn packages(arch: &str) -> Vec<Package<'_>> {
    LOCK.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields[..] {
                [a, name, _version, pool, size, sha] if a == arch => Some(Package {
                    name,
                    pool,
                    size: size.parse().ok()?,
                    sha,
                }),
                _ => None,
            }
        })
        .collect()
}

/// What `.ready` holds once this lock is installed with this layout.
fn stamp(host: Host) -> String {
    let mut hash = Sha256::new();
    hash.update(LOCK);
    hash.update(LAYOUT);
    hash.update(host.loader);
    format!("{:x}", hash.finalize())
}

/// Whether this host should have the desktop and does not have it yet.
pub fn needed(base: &Path) -> bool {
    host().is_some_and(|host| {
        fs::read_to_string(base.join("desktop").join(".ready")).ok() != Some(stamp(host))
    })
}

/// Download, verify and lay out the desktop; `progress` hears the downloaded fraction.
pub fn ensure(
    base: &Path,
    progress: &mut dyn FnMut(f64),
    run: &mut dyn FnMut(Command) -> Result<(), String>,
) -> Result<(), String> {
    let Some(host) = host() else {
        return Ok(());
    };
    if !needed(base) {
        return Ok(());
    }
    let list = packages(host.arch);
    if list.is_empty() {
        return Err("No pinned desktop packages for this architecture".into());
    }
    let cache = base.join("desktop-packages");
    fs::create_dir_all(&cache).map_err(|_| "Cannot prepare the desktop download")?;
    let total: u64 = list.iter().map(|p| p.size).sum::<u64>().max(1);
    let mut done = 0u64;
    let mirror = if host.arch == "amd64" {
        AMD64_MIRROR
    } else {
        ARM64_MIRROR
    };
    for package in &list {
        let file = package.pool.rsplit('/').next().unwrap_or(package.name);
        let target = cache.join(file);
        let mut step =
            |fraction: f64| progress((done as f64 + fraction * package.size as f64) / total as f64);
        download(
            &format!("{mirror}/{}", package.pool),
            &target,
            package.sha,
            MAX_DEB,
            &mut step,
        )
        .or_else(|_| {
            download(
                &format!("{ARCHIVE}/{file}"),
                &target,
                package.sha,
                MAX_DEB,
                &mut step,
            )
        })
        .map_err(|error| format!("Desktop package {}: {error}", package.name))?;
        done += package.size;
    }
    let final_dir = base.join("desktop");
    let staging = base.join("desktop.staging");
    let _ = fs::remove_dir_all(&staging);
    let root = staging.join("root");
    fs::create_dir_all(&root).map_err(|_| "Cannot prepare the desktop folder")?;
    for package in &list {
        let file = package.pool.rsplit('/').next().unwrap_or(package.name);
        extract_deb(&cache.join(file), &root)
            .map_err(|error| format!("Desktop package {}: {error}", package.name))?;
    }
    patch(&root, host)?;
    layout(&staging, &final_dir, host)?;
    let _ = fs::remove_dir_all(&final_dir);
    fs::rename(&staging, &final_dir).map_err(|_| "Cannot publish the desktop folder")?;
    caches(&final_dir, run)?;
    fs::write(final_dir.join(".ready"), stamp(host)).map_err(|_| "Cannot mark the desktop")?;
    let _ = fs::remove_dir_all(cache);
    Ok(())
}

/// The `data.tar.*` member of a `.deb` (an `ar` archive), decompressed.
fn deb_data(deb: &Path) -> Result<Box<dyn Read>, String> {
    let bytes = fs::read(deb).map_err(|_| "cannot read the package")?;
    let mut at = 8;
    if !bytes.starts_with(b"!<arch>\n") {
        return Err("not a Debian package".into());
    }
    while at + 60 <= bytes.len() {
        let header = &bytes[at..at + 60];
        let name = String::from_utf8_lossy(&header[..16])
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let size: usize = String::from_utf8_lossy(&header[48..58])
            .trim()
            .parse()
            .map_err(|_| "corrupt package")?;
        let body = bytes
            .get(at + 60..at + 60 + size)
            .ok_or("truncated package")?
            .to_vec();
        if name == "data.tar.zst" {
            let decoder = ruzstd::decoding::StreamingDecoder::new(io::Cursor::new(body))
                .map_err(|_| "corrupt package data")?;
            return Ok(Box::new(decoder));
        }
        if name == "data.tar.xz" {
            let mut out = Vec::new();
            lzma_rs::xz_decompress(&mut io::Cursor::new(body), &mut out)
                .map_err(|_| "corrupt package data")?;
            return Ok(Box::new(io::Cursor::new(out)));
        }
        at += 60 + size + size % 2;
    }
    Err("package has no data".into())
}

/// A path inside the root, or `None` when it would leave it.
fn confined(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The target a symlink at `link` (relative to the root) gets: absolute
/// targets point into the root; none may leave it.
fn link_target(link: &Path, target: &Path) -> Option<PathBuf> {
    let parent = link.parent().unwrap_or(Path::new(""));
    let resolved = if target.is_absolute() {
        confined(target)?
    } else {
        confined(&parent.join(target))?
    };
    let depth = parent.components().count();
    let mut relative = PathBuf::new();
    for _ in 0..depth {
        relative.push("..");
    }
    Some(relative.join(resolved))
}

fn extract_deb(deb: &Path, root: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(deb_data(deb)?);
    for entry in archive.entries().map_err(|_| "corrupt package data")? {
        let mut entry = entry.map_err(|_| "corrupt package data")?;
        let path = entry
            .path()
            .map_err(|_| "corrupt package path")?
            .into_owned();
        let Some(relative) = confined(&path) else {
            continue;
        };
        let destination = root.join(&relative);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&destination).map_err(|_| "cannot create a folder")?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|_| "cannot create a folder")?;
        }
        if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(|_| "corrupt link")?
                .ok_or("corrupt link")?
                .into_owned();
            if let Some(target) = link_target(&relative, &target) {
                let _ = fs::remove_file(&destination);
                symlink(target, &destination).map_err(|_| "cannot create a link")?;
            }
        } else if kind.is_file() {
            let mode = entry.header().mode().unwrap_or(0o644) & 0o755;
            let _ = fs::remove_file(&destination);
            let mut out = fs::File::create(&destination).map_err(|_| "cannot write a file")?;
            io::copy(&mut entry, &mut out).map_err(|_| "cannot write a file")?;
            fs::set_permissions(&destination, fs::Permissions::from_mode(mode | 0o600))
                .map_err(|_| "cannot write a file")?;
        }
    }
    Ok(())
}

/// The directories compiled into binaries, each replaced, in this copy only,
/// by a path of at most its length (NUL-padded).
fn patches(triplet: &str) -> Vec<(&'static str, String, &'static str)> {
    vec![
        ("usr/bin/Xtigervnc", "/usr/bin".into(), "."),
        (
            "usr/bin/xfce4-panel",
            format!("/usr/lib/{triplet}/xfce4/panel/plugins"),
            "/proc/self/fd/87",
        ),
        (
            "usr/bin/xfce4-panel",
            "/usr/share/xfce4/panel/plugins".into(),
            "/proc/self/fd/86",
        ),
        (
            "usr/bin/xfce4-panel",
            format!("/usr/lib/{triplet}/xfce4/panel/wrapper"),
            "/proc/self/fd/83/wrapper",
        ),
        (
            "usr/bin/xfwm4",
            "/usr/share/xfwm4".into(),
            "/proc/self/fd/85",
        ),
        (
            "usr/bin/xfwm4",
            "/usr/share/themes".into(),
            "/proc/self/fd/84",
        ),
    ]
}

fn patch_bytes(data: &mut [u8], old: &str, new: &str) -> Result<(), String> {
    let needle = [b"\0", old.as_bytes(), b"\0"].concat();
    let found: Vec<usize> = data
        .windows(needle.len())
        .enumerate()
        .filter(|(_, window)| *window == needle.as_slice())
        .map(|(at, _)| at + 1)
        .collect();
    if found.len() != 1 || new.len() > old.len() {
        return Err(format!("cannot relocate {old} ({} matches)", found.len()));
    }
    let at = found[0];
    data[at..at + old.len()].fill(0);
    data[at..at + new.len()].copy_from_slice(new.as_bytes());
    Ok(())
}

fn patch(root: &Path, host: Host) -> Result<(), String> {
    for (file, old, new) in patches(host.triplet) {
        let path = root.join(file);
        let mut data = fs::read(&path).map_err(|_| format!("Desktop file {file} is missing"))?;
        patch_bytes(&mut data, &old, new).map_err(|error| format!("Desktop {file}: {error}"))?;
        fs::write(&path, data).map_err(|_| format!("Cannot write desktop {file}"))?;
    }
    Ok(())
}

/// A shell word for `text`.
fn quote(text: &Path) -> String {
    format!("'{}'", text.to_string_lossy().replace('\'', r"'\''"))
}

/// Whether a binary of the copy goes on Hermes's `PATH`: the X and Xfce
/// programs Hermes and its desktop start by name, not the general tools
/// (GLib, fontconfig, D-Bus) that would shadow the host's own.
fn exposed(name: &str) -> bool {
    (name.starts_with(['x', 'X']) || name.starts_with("exo-")) && !name.starts_with("xdg-")
        || matches!(name, "dbus-run-session" | "dbus-launch" | "setxkbmap")
}

fn write_script(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|_| "Cannot write the desktop launchers")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|_| "Cannot write the desktop launchers".into())
}

/// Wrappers, environment and D-Bus files, written into `staging` with the
/// paths they will have once it becomes `dir`.
fn layout(staging: &Path, dir: &Path, host: Host) -> Result<(), String> {
    let root = dir.join("root");
    let lib = |path: &str| root.join(format!("usr/lib/{}/{path}", host.triplet));
    let libs = [
        root.join(format!("usr/lib/{}", host.triplet)),
        root.join(format!("lib/{}", host.triplet)),
        lib("xfce4/panel/plugins"),
    ]
    .iter()
    .map(|path| path.to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(":");
    let loader = Path::new(host.loader);
    let env = dir.join("env");
    let share = root.join("usr/share");
    let xdg_data = share.to_string_lossy().into_owned();
    let xdg_config = root.join("etc/xdg").to_string_lossy().into_owned();
    // Sourced by every wrapper; a nested one does not add the copy twice.
    let environment = format!(
        "case \":${{XDG_DATA_DIRS:-}}:\" in *:{data}:*) ;; *) XDG_DATA_DIRS={data_q}:${{XDG_DATA_DIRS:-/usr/local/share:/usr/share}} ;; esac\n\
         case \":${{XDG_CONFIG_DIRS:-}}:\" in *:{config}:*) ;; *) XDG_CONFIG_DIRS={config_q}:${{XDG_CONFIG_DIRS:-/etc/xdg}} ;; esac\n\
         export XDG_DATA_DIRS XDG_CONFIG_DIRS\n\
         export GDK_PIXBUF_MODULE_FILE={pixbuf} GSETTINGS_SCHEMA_DIR={schemas} GSETTINGS_BACKEND=memory\n\
         export GIO_MODULE_DIR={gio} FONTCONFIG_FILE={fonts} XLOCALEDIR={locale}\n\
         export GTK_PATH={gtk} XKB_CONFIG_ROOT={xkb}\n",
        data = xdg_data,
        data_q = quote(&share),
        config = xdg_config,
        config_q = quote(&root.join("etc/xdg")),
        pixbuf = quote(&dir.join("loaders.cache")),
        schemas = quote(&share.join("glib-2.0/schemas")),
        gio = quote(&dir.join("gio-modules")),
        fonts = quote(&dir.join("fonts.conf")),
        locale = quote(&share.join("X11/locale")),
        gtk = quote(&lib("gtk-3.0")),
        xkb = quote(&share.join("X11/xkb")),
    );
    for folder in ["bin", "tools", "xkb", "gio-modules", "dbus/services"] {
        fs::create_dir_all(staging.join(folder))
            .map_err(|_| "Cannot prepare the desktop folder")?;
    }
    write_script(&staging.join("env"), &environment)?;
    let launch = |name: &str, target: &Path, before: &str, args: &str| {
        format!(
            "#!/bin/bash\n. {env}\n{before}exec {loader} --library-path {libs} --argv0 {name} {target} {args}\"$@\"\n",
            env = quote(&env),
            loader = quote(loader),
            libs = quote(Path::new(&libs)),
            name = quote(Path::new(name)),
            target = quote(target),
        )
    };
    // Every program of the copy has a wrapper in tools/; bin/ (on PATH) the exposed ones.
    let staged_bin = staging.join("root/usr/bin");
    let mut names: Vec<String> = fs::read_dir(&staged_bin)
        .map_err(|_| "Desktop programs are missing")?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in &names {
        let script = launch(name, &root.join("usr/bin").join(name), "", "");
        write_script(&staging.join("tools").join(name), &script)?;
        if exposed(name) {
            write_script(&staging.join("bin").join(name), &script)?;
        }
    }
    let xkb_dir = share.join("X11/xkb");
    // Xvnc runs `./xkbcomp` (patched) from xkb/, and makes its socket folder,
    // which only root creates for it.
    write_script(
        &staging.join("bin/Xvnc"),
        &format!(
            "#!/bin/bash\nmkdir -p -m 1777 /tmp/.X11-unix 2>/dev/null\ncd {xkb} || exit 1\nexec {loader} --library-path {libs} --argv0 Xvnc {xvnc} -xkbdir {xkb_dir} \"$@\"\n",
            xkb = quote(&dir.join("xkb")),
            loader = quote(loader),
            libs = quote(Path::new(&libs)),
            xvnc = quote(&root.join("usr/bin/Xtigervnc")),
            xkb_dir = quote(&xkb_dir),
        ),
    )?;
    write_script(
        &staging.join("xkb/xkbcomp"),
        &launch("xkbcomp", &root.join("usr/bin/xkbcomp"), "", ""),
    )?;
    write_script(
        &staging.join("bin/setxkbmap"),
        &launch(
            "setxkbmap",
            &root.join("usr/bin/setxkbmap"),
            "",
            &format!("-I{} ", quote(&xkb_dir)),
        ),
    )?;
    let panel = lib("xfce4/panel");
    write_script(
        &staging.join("bin/xfce4-panel"),
        &launch(
            "xfce4-panel",
            &root.join("usr/bin/xfce4-panel"),
            &format!(
                "exec 87<{} 86<{} 83<{}\n",
                quote(&panel.join("plugins")),
                quote(&share.join("xfce4/panel/plugins")),
                quote(&panel)
            ),
            "",
        ),
    )?;
    write_script(
        &staging.join("bin/xfwm4"),
        &launch(
            "xfwm4",
            &root.join("usr/bin/xfwm4"),
            &format!(
                "exec 85<{} 84<{}\n",
                quote(&share.join("xfwm4")),
                quote(&share.join("themes"))
            ),
            "",
        ),
    )?;
    // The panel runs out-of-process plugins (the systray) through
    // `/proc/self/fd/83/wrapper-2.0`, a path only it can open: the script
    // there names its real one in its `#!` line.
    let staged_panel = staging.join(format!("root/usr/lib/{}/xfce4/panel", host.triplet));
    fs::rename(
        staged_panel.join("wrapper-2.0"),
        staged_panel.join("wrapper-2.0.real"),
    )
    .map_err(|_| "Desktop panel wrapper is missing")?;
    write_script(
        &staged_panel.join("wrapper-2.0"),
        &format!(
            "#!/bin/bash {}\n",
            dir.join("panel-wrapper").to_string_lossy()
        ),
    )?;
    write_script(
        &staging.join("panel-wrapper"),
        &launch(
            "wrapper-2.0",
            &panel.join("wrapper-2.0.real"),
            &format!("shift\nexec 87<{}\n", quote(&panel.join("plugins"))),
            "",
        ),
    )?;
    // D-Bus: the session bus uses the copy's daemon, configuration and services.
    write_script(
        &staging.join("bin/dbus-run-session"),
        &format!(
            "#!/bin/sh\nexec {tool} --config-file={conf} --dbus-daemon={daemon} \"$@\"\n",
            tool = quote(&dir.join("tools/dbus-run-session")),
            conf = quote(&dir.join("dbus/session.conf")),
            daemon = quote(&dir.join("tools/dbus-daemon")),
        ),
    )?;
    let session = fs::read_to_string(staging.join("root/usr/share/dbus-1/session.conf"))
        .map_err(|_| "Desktop D-Bus configuration is missing")?;
    let services = dir.join("dbus/services");
    let session = session.replace(
        "<standard_session_servicedirs />",
        &format!("<servicedir>{}</servicedir>", xml(&services)),
    );
    if !session.contains("<servicedir>") {
        return Err("Desktop D-Bus configuration has no service folder".into());
    }
    fs::write(staging.join("dbus/session.conf"), session)
        .map_err(|_| "Cannot write the desktop D-Bus configuration")?;
    let staged_services = staging.join("root/usr/share/dbus-1/services");
    for entry in fs::read_dir(&staged_services)
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let mut lines = Vec::new();
        let mut usable = false;
        for line in text.lines() {
            if let Some(command) = line.strip_prefix("Exec=") {
                let (program, rest) = command.split_once(' ').unwrap_or((command, ""));
                let Some(relative) = confined(Path::new(program)) else {
                    continue;
                };
                if !staging.join("root").join(&relative).is_file() {
                    continue;
                }
                let name = relative
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let wrapper = staging.join("tools").join(&name);
                if !wrapper.exists() {
                    write_script(&wrapper, &launch(&name, &root.join(&relative), "", ""))?;
                }
                lines.push(format!(
                    "Exec={} {rest}",
                    dir.join("tools").join(&name).to_string_lossy()
                ));
                usable = true;
            } else {
                lines.push(line.to_owned());
            }
        }
        if usable {
            fs::write(
                staging.join("dbus/services").join(entry.file_name()),
                lines.join("\n") + "\n",
            )
            .map_err(|_| "Cannot write the desktop D-Bus services")?;
        }
    }
    fs::write(
        staging.join("fonts.conf"),
        format!(
            "<?xml version=\"1.0\"?>\n<!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n<fontconfig>\n\
             <dir>{fonts}</dir><dir>/usr/share/fonts</dir><dir>/usr/local/share/fonts</dir><dir prefix=\"xdg\">fonts</dir>\n\
             <cachedir prefix=\"xdg\">fontconfig</cachedir>\n<include ignore_missing=\"yes\">{conf}</include>\n</fontconfig>\n",
            fonts = xml(&share.join("fonts")),
            conf = xml(&root.join("etc/fonts/conf.d")),
        ),
    )
    .map_err(|_| "Cannot write the desktop font configuration")?;
    Ok(())
}

fn xml(path: &Path) -> String {
    path.to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The caches maintainer scripts would build: MIME types (GTK recognises
/// images by them), GSettings schemas and gdk-pixbuf's loaders.
fn caches(dir: &Path, run: &mut dyn FnMut(Command) -> Result<(), String>) -> Result<(), String> {
    let share = dir.join("root/usr/share");
    let tool = |name: &str| dir.join("tools").join(name);
    let host = host().ok_or("Desktop host changed")?;
    let mut mime = Command::new(tool("update-mime-database"));
    mime.arg(share.join("mime"));
    run(mime)?;
    let mut schemas = Command::new(tool("glib-compile-schemas"));
    schemas.arg(share.join("glib-2.0/schemas"));
    run(schemas)?;
    let pixbuf = dir.join(format!("root/usr/lib/{}/gdk-pixbuf-2.0", host.triplet));
    // The query tool lives outside usr/bin: run it through the loader.
    let mut loaders = Command::new(host.loader);
    loaders
        .arg("--library-path")
        .arg(format!(
            "{}:{}",
            dir.join(format!("root/usr/lib/{}", host.triplet))
                .to_string_lossy(),
            dir.join(format!("root/lib/{}", host.triplet))
                .to_string_lossy()
        ))
        .arg(pixbuf.join("gdk-pixbuf-query-loaders"))
        .arg("--update-cache")
        .env("GDK_PIXBUF_MODULE_FILE", dir.join("loaders.cache"))
        .env("GDK_PIXBUF_MODULEDIR", pixbuf.join("2.10.0/loaders"))
        .env("GIO_MODULE_DIR", dir.join("gio-modules"));
    run(loaders)?;
    if !dir.join("loaders.cache").is_file() {
        return Err("Desktop image loaders were not registered".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Installs the desktop into `POM_HERMES_DESKTOP_DIR` (or a temporary
    /// folder) and starts its X server: `cargo test --locked
    /// desktop::tests::installs_and_starts_without_root -- --ignored --nocapture`.
    #[test]
    #[ignore = "downloads ~48 MB of Ubuntu packages"]
    fn installs_and_starts_without_root() {
        let Some(host) = host() else {
            eprintln!("this host cannot run the desktop");
            return;
        };
        let base = std::env::var_os("POM_HERMES_DESKTOP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("pom-hermes-desktop-{}", std::process::id()))
            });
        fs::create_dir_all(&base).unwrap();
        let mut last = 0.0;
        ensure(
            &base,
            &mut |done| {
                assert!(done + 1e-9 >= last, "progress went back");
                last = done;
            },
            &mut |mut command| {
                let status = command.status().map_err(|e| e.to_string())?;
                status
                    .success()
                    .then_some(())
                    .ok_or(format!("{command:?}: {status}"))
            },
        )
        .unwrap();
        assert!(!needed(&base));
        assert_eq!(
            fs::read_to_string(base.join("desktop/.ready")).unwrap(),
            stamp(host)
        );
        let bin = base.join("desktop/bin");
        for name in [
            "Xvnc",
            "xfwm4",
            "xfce4-panel",
            "xfdesktop",
            "xfsettingsd",
            "dbus-run-session",
            "xauth",
            "xdpyinfo",
            "setxkbmap",
            "xprop",
            "xfce4-terminal",
        ] {
            assert!(bin.join(name).is_file(), "{name}");
        }
        let display = format!(":{}", 90 + std::process::id() % 9);
        let mut xvnc = Command::new(bin.join("Xvnc"))
            .args([
                &display,
                "-geometry",
                "800x600",
                "-SecurityTypes",
                "None",
                "-rfbport",
                "-1",
            ])
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut answered = false;
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if Command::new(bin.join("xdpyinfo"))
                .args(["-display", &display])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                answered = true;
                break;
            }
        }
        let keymap = Command::new(bin.join("setxkbmap"))
            .args(["-display", &display, "us"])
            .status();
        let _ = xvnc.kill();
        let _ = xvnc.wait();
        assert!(answered, "Xvnc did not answer");
        assert!(keymap.unwrap().success(), "setxkbmap failed");
    }

    #[test]
    fn the_lock_pins_both_architectures_with_hashes() {
        for arch in ["amd64", "arm64"] {
            let list = packages(arch);
            assert!(list.len() > 150, "{arch}: {}", list.len());
            for wanted in [
                "tigervnc-standalone-server",
                "xfwm4",
                "xfce4-panel",
                "xfdesktop4",
                "xauth",
            ] {
                assert!(
                    list.iter().any(|p| p.name == wanted),
                    "{arch} lacks {wanted}"
                );
            }
            for package in &list {
                assert_eq!(package.sha.len(), 64);
                assert!(package.pool.starts_with("pool/") && package.pool.ends_with(".deb"));
                assert!(!matches!(package.name, "libc6" | "perl" | "python3"));
            }
        }
    }

    #[test]
    fn links_and_paths_stay_inside_the_root() {
        assert_eq!(confined(Path::new("./usr/bin/x")), Some("usr/bin/x".into()));
        assert_eq!(confined(Path::new("../etc/passwd")), None);
        assert_eq!(confined(Path::new("usr/../../x")), None);
        let link = Path::new("usr/lib/x/libfoo.so.1");
        assert_eq!(
            link_target(link, Path::new("libfoo.so.1.2")),
            Some("../../../usr/lib/x/libfoo.so.1.2".into())
        );
        assert_eq!(
            link_target(link, Path::new("/etc/fonts/a.conf")),
            Some("../../../etc/fonts/a.conf".into())
        );
        assert_eq!(
            link_target(link, Path::new("../../../../../etc/shadow")),
            None
        );
    }

    #[test]
    fn a_compiled_path_is_replaced_once_and_padded() {
        let mut data = b"ab\0/usr/bin\0cd\0/usr/bin/x\0".to_vec();
        patch_bytes(&mut data, "/usr/bin", ".").unwrap();
        assert_eq!(data, b"ab\0.\0\0\0\0\0\0\0\0cd\0/usr/bin/x\0");
        assert!(
            patch_bytes(&mut data, "/usr/bin", ".").is_err(),
            "already patched"
        );
        let mut twice = b"\0/a\0\0/a\0".to_vec();
        assert!(patch_bytes(&mut twice, "/a", "b").is_err());
        let mut short = b"\0/a\0".to_vec();
        assert!(patch_bytes(&mut short, "/a", "/long").is_err());
        for (_, old, new) in patches("aarch64-linux-gnu")
            .iter()
            .chain(&patches("x86_64-linux-gnu"))
        {
            assert!(new.len() <= old.len(), "{old}");
        }
    }

    #[test]
    fn only_desktop_programs_shadow_the_host() {
        for name in [
            "Xvnc",
            "xfwm4",
            "xauth",
            "setxkbmap",
            "dbus-run-session",
            "exo-open",
            "xfce4-terminal",
        ] {
            assert!(exposed(name), "{name}");
        }
        for name in [
            "gio",
            "gsettings",
            "fc-list",
            "dbus-send",
            "xdg-open",
            "glib-compile-schemas",
        ] {
            assert!(!exposed(name), "{name}");
        }
        assert_eq!(parse_version("2.39"), Some((2, 39)));
        assert!(parse_version("2.35").unwrap() < GLIBC);
        assert_eq!(quote(Path::new("/a b/it's")), r"'/a b/it'\''s'");
    }
}
