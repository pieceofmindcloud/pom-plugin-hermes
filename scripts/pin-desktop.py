#!/usr/bin/env python3
"""Pin the Hermes Bot Desktop packages (Linux) into `src/desktop.lock`.

Hermes's Bot Desktop (`bots/desktop/runtime.py` `PACKAGES["apt"]`) needs Xvnc
and XFCE, which upstream installs with `sudo apt-get`. POM has no root, so the
plugin installs the same Ubuntu 24.04 packages into its own folder instead
(`src/desktop.rs`). This script resolves their dependency closure from the
Ubuntu indexes and writes one line per package and architecture:

    <arch> <package> <version> <pool path> <size> <sha256>

amd64 comes from a fixed snapshot.ubuntu.com timestamp, so every URL stays
valid; arm64 (ports, not in the snapshot) from ports.ubuntu.com, with
Launchpad's archive of every published file as the fallback. Run it again to
move to newer packages: `scripts/pin-desktop.py [SNAPSHOT]`.
"""

import lzma
import re
import sys
import urllib.request
from pathlib import Path

SNAPSHOT = sys.argv[1] if len(sys.argv) > 1 else "20261215T000000Z"
MIRRORS = {
    "amd64": f"https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}",
    "arm64": "https://ports.ubuntu.com/ubuntu-ports",
}
POCKETS = ("noble", "noble-updates", "noble-security")
# Upstream's apt list, plus the tools that build GTK's caches after extraction.
WANTED = ("tigervnc-standalone-server xfce4-panel xfwm4 xfdesktop4 xfce4-settings xfce4-terminal "
          "dbus-x11 x11-xserver-utils x11-utils x11-xkb-utils xauth fonts-dejavu-core "
          "libgdk-pixbuf2.0-bin libglib2.0-bin fontconfig adwaita-icon-theme shared-mime-info").split()
# Not installed: glibc comes from the host (the loader runs these binaries); the
# rest are interpreters, compilers, init and package tooling that only scripts
# the Bot Desktop never runs (vncserver, xrdb's cpp, maintainer scripts) use,
# and Mesa's DRI drivers (LLVM, ~150 MB): Xvnc runs without accelerated GLX.
SKIP = set("""
libc6 libc-bin libc-dev-bin libcrypt1 base-files base-passwd bash coreutils dash debconf debianutils
diffutils dpkg findutils grep gzip hostname init-system-helpers login mount ncurses-base ncurses-bin
passwd perl perl-base perl-modules-5.38 libperl5.38t64 sed sensible-utils sysvinit-utils tar util-linux
adduser lsb-base ucf systemd systemd-sysv systemd-dev libpam-systemd libnss-systemd dbus-system-bus-common
dbus-user-session python3 python3-minimal python3.12 python3.12-minimal libpython3-stdlib
libpython3.12-minimal libpython3.12-stdlib cpp cpp-13 cpp-13-x86-64-linux-gnu cpp-13-aarch64-linux-gnu
gcc-13-base libfile-readbackwards-perl libgl1-mesa-dri mesa-libgallium libllvm20 libllvm19 libllvm17
mesa-vulkan-drivers libvulkan1 dconf-service dconf-gsettings-backend policykit-1 polkitd pkexec
python3-urllib3 xdg-user-dirs desktop-file-utils gvfs gvfs-daemons udisks2 upower
""".split())


def index(arch):
    """Every package of the pockets, newest version first per name."""
    found = {}
    for pocket in POCKETS:
        for component in ("main", "universe"):
            url = f"{MIRRORS[arch]}/dists/{pocket}/{component}/binary-{arch}/Packages.xz"
            text = lzma.decompress(urllib.request.urlopen(url, timeout=120).read()).decode()
            for stanza in text.split("\n\n"):
                fields = dict(re.findall(r"^([\w-]+): (.*)$", stanza, re.M))
                if "Package" not in fields:
                    continue
                current = found.get(fields["Package"])
                if current is None or newer(fields["Version"], current["Version"]):
                    found[fields["Package"]] = fields
    return found


def newer(a, b):
    import subprocess
    return subprocess.run(["dpkg", "--compare-versions", a, "gt", b]).returncode == 0 if a != b else False


def resolve(packages):
    provides = {}
    for name, fields in packages.items():
        for item in fields.get("Provides", "").split(","):
            item = item.strip().split(" ")[0]
            if item:
                provides.setdefault(item, name)
    chosen, queue, why = {}, [(name, None) for name in WANTED], {}
    while queue:
        name, parent = queue.pop()
        name = name if name in packages else provides.get(name, name)
        if name in chosen or name in SKIP:
            continue
        if name not in packages:
            sys.exit(f"cannot resolve {name}")
        chosen[name] = fields = packages[name]
        why[name] = parent
        for relation in ("Pre-Depends", "Depends"):
            for group in fields.get(relation, "").split(","):
                options = [re.sub(r"[\s(:].*", "", o.strip()) for o in group.split("|") if o.strip()]
                if not options or any(o in SKIP for o in options):
                    continue
                present = [o for o in options if o in chosen]
                queue.append((present[0] if present else next(
                    (o for o in options if o in packages), options[0]), name))
    for name in chosen:
        if name.startswith(("python3", "perl", "libllvm")):
            sys.exit(f"{name} pulled by {why[name]}: add it to SKIP or justify it")
    return chosen


def main():
    lines = ["# Generated by scripts/pin-desktop.py; do not edit.",
             f"# snapshot {SNAPSHOT}"]
    for arch in MIRRORS:
        chosen = resolve(index(arch))
        total = sum(int(f["Size"]) for f in chosen.values())
        print(f"{arch}: {len(chosen)} packages, {total / 1e6:.1f} MB", file=sys.stderr)
        for name in sorted(chosen):
            f = chosen[name]
            lines.append(f"{arch} {name} {f['Version']} {f['Filename']} {f['Size']} {f['SHA256']}")
    Path(__file__).resolve().parents[1].joinpath("src/desktop.lock").write_text("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
