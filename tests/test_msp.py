def test_golden_fixture_yields_delta_final_and_usage():
    from muse_cli_bridge.engines.msp import parse_event
    lines = open("tests/fixtures/msp_echo.jsonl", encoding="utf-8").read().splitlines()
    chunks = [c for line in lines if (c := parse_event(line))]
    kinds = {c.kind for c in chunks}
    assert "text_delta" in kinds and "final" in kinds and "usage" in kinds
    assert any(c.text == "echo: say hello" for c in chunks)

def test_unknown_payload_type_is_ignored():
    from muse_cli_bridge.engines.msp import parse_event
    line = '{"payload_type":"brand.new.event","payload":{}}'
    assert parse_event(line) is None

def test_malformed_line_is_ignored():
    from muse_cli_bridge.engines.msp import parse_event
    assert parse_event("not json") is None
