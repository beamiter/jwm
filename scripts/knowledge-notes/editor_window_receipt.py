"""Validate a newly routed Files window on the fixture's private AT-SPI bus."""
from collections.abc import Iterable
from exact_quote import Receipt, character_range, verify


def reader_receipt(atspi, nodes: Iterable, fixture: dict) -> Receipt:
    """Read only from descendants of the new dedicated Files window."""
    body = fixture["source_text"]
    quote = fixture["quote"]
    byte_start = fixture["quote_byte_start"]
    first = body.index(quote)
    second = character_range(body, quote, byte_start)[0]
    candidates = []
    for node in nodes:
        text = node.get_text_iface()
        if text is None or atspi.Text.get_character_count(text) != len(body):
            continue
        if atspi.Text.get_text(text, 0, len(body)) == body:
            candidates.append(text)
    if len(candidates) != 1:
        raise ValueError(f"expected one exact reader in new Files window, got {len(candidates)}")
    (text,) = candidates
    if atspi.Text.get_n_selections(text) != 1:
        raise ValueError("expected exactly one selected quote")
    selected = atspi.Text.get_selection(text, 0)
    if selected is None:
        raise ValueError("Files selection is unavailable")
    earlier, _, _ = atspi.Text.get_attribute_run(text, first, False)
    intended, lo, hi = atspi.Text.get_attribute_run(text, second, False)
    receipt = Receipt(
        body,
        (selected.start_offset, selected.end_offset),
        dict(earlier or {}),
        dict(intended or {}),
        (lo, hi),
    )
    verify(receipt, body, quote, byte_start)
    return receipt
