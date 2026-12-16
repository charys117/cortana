import importlib

from src.core import version


def test_env_wins(monkeypatch):
    monkeypatch.setenv("CORTANA_VERSION", "9.8.7")
    monkeypatch.setenv("CORTANA_COMMIT", "abc123")
    try:
        importlib.reload(version)
        assert version.VERSION == "9.8.7"
        assert version.COMMIT == "abc123"
    finally:
        monkeypatch.delenv("CORTANA_VERSION")
        monkeypatch.delenv("CORTANA_COMMIT")
        importlib.reload(version)


def test_local_checkout_falls_back_to_version_file(monkeypatch):
    monkeypatch.delenv("CORTANA_VERSION", raising=False)
    importlib.reload(version)
    expected = (version._VERSION_FILE.read_text().strip()) + "+local"
    assert version.VERSION == expected
