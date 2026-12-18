"""Register POM as a named Hermes provider without changing the chosen model,
and POM's /mcp as the Hermes MCP server `pom` when the node provisioned a key.

Runs under Hermes's managed Python, not the host's. Never prints credentials.
Only the `providers.pom` and `mcp_servers.pom` entries owned by this
integration are updated; the keys live only in Hermes's owner-only `.env`.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import urllib.request

from pm.environments import activate_dependencies

root = Path(__file__).resolve().parent / "source"
activate_dependencies(root)
from hermes_cli.config import load_config, save_config


def model_ids(url, key):
    try:
        request = urllib.request.Request(url + "/models", headers={"Authorization": "Bearer " + key})
        with urllib.request.urlopen(request, timeout=3) as response:
            payload = json.load(response)
        data = payload.get("data", [])
        if not isinstance(data, list):
            return None
        return sorted({item["id"] for item in data if isinstance(item, dict)
                       and isinstance(item.get("id"), str) and 0 < len(item["id"]) <= 200})[:512]
    except (OSError, ValueError, TypeError, KeyError):
        # An offline deployment does not disable the provider. Hermes's model
        # picker can still discover models from /v1/models on explicit refresh.
        return None


MCP_AUTHORIZATION = "Bearer ${POM_MCP_KEY}"


def set_secrets(home, secrets):
    path = home / ".env"
    if path.is_symlink():
        raise RuntimeError("Hermes credentials path is a symlink")
    old = path.read_text(encoding="utf-8") if path.exists() else ""
    names = "|".join(re.escape(name) for name in secrets)
    lines = [line for line in old.splitlines() if not re.match(r"^\s*(%s)\s*=" % names, line)]
    lines.extend(f"{name}={value}" for name, value in secrets.items())
    updated = "\n".join(lines) + "\n"
    if updated == old:
        return
    fd, name = tempfile.mkstemp(prefix=".pom-env-", dir=home)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            output.write(updated)
        os.chmod(name, 0o600)
        os.replace(name, path)
    finally:
        if os.path.exists(name):
            os.unlink(name)


def mcp_server(config, mcp_url):
    """Whether `mcp_servers.pom` now points at POM's /mcp with the key from
    `.env`: False when it already did, None when a Hermes user owns a server
    named `pom` (left as it is)."""
    servers = config.get("mcp_servers") or {}
    if not isinstance(servers, dict):
        return None
    existing = servers.get("pom")
    if existing is not None and (not isinstance(existing, dict) or
                                 (existing.get("headers") or {}).get("Authorization") != MCP_AUTHORIZATION):
        print("Hermes MCP server 'pom' belongs to the user: left as it is", file=sys.stderr)
        return None
    server = dict(existing or {})
    server.update({"url": mcp_url, "headers": {"Authorization": MCP_AUTHORIZATION}})
    if server == existing:
        return False
    servers["pom"] = server
    config["mcp_servers"] = servers
    return True


def check_mcp(mcp_url, mcp_key):
    if mcp_url is not None and not re.fullmatch(r"http://(?:127\.0\.0\.1|localhost|\[::1\]):[0-9]+/mcp", mcp_url):
        raise ValueError("POM MCP must be a loopback /mcp endpoint")
    if mcp_key is not None and not re.fullmatch(r"[A-Za-z0-9._~-]+", mcp_key):
        raise ValueError("Invalid POM MCP key")


def connect_mcp(mcp_url, mcp_key):
    """Only `mcp_servers.pom` and its key, in the Hermes home of this process:
    a named profile, whose configuration and secrets are its own."""
    check_mcp(mcp_url, mcp_key)
    config = load_config()
    updated = mcp_server(config, mcp_url)
    if updated is None:
        return
    set_secrets(Path(os.environ["HERMES_HOME"]), {"POM_MCP_KEY": mcp_key})
    if updated:
        save_config(config)


def named_profiles():
    """The live named profiles' homes, as Hermes lists them (removed ones are
    left out); none when the list cannot be read."""
    try:
        from hermes_cli.profiles import list_profiles
        return [info.path for info in list_profiles(lazy_skill_count=True) if not info.is_default]
    except Exception:
        return []


def connect_profiles(mcp_url, mcp_key):
    """POM's /mcp in every named profile too. Hermes resolves a profile's
    configuration and secrets from its home, so each one is registered by this
    script under `HERMES_HOME=<profile>`. A profile that fails is reported
    (never its key) and does not stop the others."""
    env = {name: value for name, value in os.environ.items() if name != "POM_GATEWAY_KEY"}
    for home in named_profiles():
        try:
            result = subprocess.run(
                [sys.executable, str(Path(__file__).resolve()), "--profile-mcp", mcp_url],
                env={**env, "HERMES_HOME": str(home), "POM_MCP_SECRET": mcp_key},
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, timeout=120,
            )
            failed = result.returncode != 0
        except (OSError, subprocess.SubprocessError):
            failed = True
        if failed:
            print(f"POM MCP not registered in Hermes profile {home.name}", file=sys.stderr)


def connect(url, key, mcp_url=None, mcp_key=None):
    if not re.fullmatch(r"http://(?:127\.0\.0\.1|localhost|\[::1\]):[0-9]+/v1", url):
        raise ValueError("POM gateway must be a loopback /v1 endpoint")
    if not re.fullmatch(r"[A-Za-z0-9._~-]+", key):
        raise ValueError("Invalid POM API key")
    home = Path(os.environ["HERMES_HOME"])
    config = load_config()
    providers = config.get("providers") or {}
    if not isinstance(providers, dict):
        raise ValueError("Hermes providers configuration is not a mapping")
    existing = providers.get("pom")
    if existing is not None and (not isinstance(existing, dict) or
                                 existing.get("base_url") != url or
                                 existing.get("key_env") != "POM_API_KEY"):
        # Never hijack a provider created by a Hermes user.
        raise ValueError("Hermes provider 'pom' already belongs to a different endpoint")
    check_mcp(mcp_url, mcp_key)
    ids = model_ids(url, key)
    provider = dict(existing or {})
    provider.update({"name": "POM", "base_url": url, "key_env": "POM_API_KEY"})
    if ids is not None:
        provider["models"] = {model: {} for model in ids}
    secrets = {"POM_API_KEY": key}
    changed = provider != existing
    if provider != existing:
        providers["pom"] = provider
        config["providers"] = providers
    if mcp_url and mcp_key:
        updated = mcp_server(config, mcp_url)
        if updated is not None:
            secrets["POM_MCP_KEY"] = mcp_key
            changed = changed or updated
    set_secrets(home, secrets)
    if changed:
        save_config(config)
    if mcp_url and mcp_key:
        connect_profiles(mcp_url, mcp_key)


if __name__ == "__main__":
    if sys.argv[1] == "--profile-mcp":
        connect_mcp(sys.argv[2], os.environ["POM_MCP_SECRET"])
    else:
        connect(sys.argv[1], os.environ["POM_GATEWAY_KEY"],
                sys.argv[2] if len(sys.argv) > 2 else None, os.environ.get("POM_MCP_SECRET"))
