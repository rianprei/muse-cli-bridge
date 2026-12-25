# tests/test_auth.py
from muse_cli_bridge.auth import discover_credentials


def test_core_types_are_frozen_and_typed():
    import dataclasses

    from muse_cli_bridge.models import ChatRequest, Chunk, Health
    assert dataclasses.is_dataclass(Chunk) and Chunk.__dataclass_params__.frozen
    assert Chunk(kind="text_delta", text="hi").text == "hi"
    assert ChatRequest(messages=[]).stream is True
    assert Health(status="ok").status == "ok"

def test_credential_discovery_rejects_loose_mode(tmp_path, monkeypatch):
    noise = tmp_path / "cookies.txt"
    noise.write_text("hatch_sess=x")
    noise.chmod(0o644)
    monkeypatch.setenv("MUSE_CLI_BRIDGE_COOKIE_PATH", str(noise))
    creds = discover_credentials()
    assert creds["noise"].present is True
    assert creds["noise"].mode_ok is False
    assert "hatch_sess" not in str(creds)

def test_credential_discovery_reports_missing_official(tmp_path, monkeypatch):
    monkeypatch.setenv("MUSE_CLI_BRIDGE_AUTH_PATH", str(tmp_path / "auth.json"))
    creds = discover_credentials()
    assert creds["official"].present is False

def test_cdp_default_path_is_repo_data_dir(monkeypatch):
    from pathlib import Path

    monkeypatch.delenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", raising=False)
    project_root = Path(__file__).resolve().parents[1]
    candidates = [
        project_root.parent / "muse-bridge" / "data" / "accounts.json",
        project_root.parent / "data" / "accounts.json",
    ]
    expected = next((p for p in candidates if p.parent.is_dir()), candidates[0])
    assert discover_credentials()["cdp"].path == expected

def test_cdp_data_dir_env_points_at_accounts_json(tmp_path, monkeypatch):
    monkeypatch.setenv("MUSE_CLI_BRIDGE_CDP_DATA_DIR", str(tmp_path))
    creds = discover_credentials()
    assert creds["cdp"].present is False

    accounts = tmp_path / "accounts.json"
    accounts.touch()
    accounts.chmod(0o600)
    creds = discover_credentials()
    assert creds["cdp"].present is True
    assert creds["cdp"].mode_ok is True
    assert creds["cdp"].path == accounts
