"""Pure receipt checks for the future Files AT-SPI adapter; no GUI transport."""
from dataclasses import dataclass


@dataclass(frozen=True)
class Receipt:
    text: str
    selection: tuple[int, int]
    first_style: dict[str, str]
    second_style: dict[str, str]
    second_run: tuple[int, int]


def character_range(body: str, quote: str, byte_start: int) -> tuple[int, int]:
    """Convert the independently seeded expected range, not a UI-reported match."""
    encoded, payload = body.encode("utf-8"), quote.encode("utf-8")
    if byte_start < 0 or not payload or encoded[byte_start : byte_start + len(payload)] != payload:
        raise ValueError("fixture excerpt does not match the seeded bytes")
    start = len(encoded[:byte_start].decode("utf-8"))
    return start, start + len(quote)


def verify(receipt: Receipt, body: str, quote: str, byte_start: int) -> None:
    expected = character_range(body, quote, byte_start)
    if receipt.text != body or tuple(sorted(receipt.selection)) != expected:
        raise ValueError("wrong document or selected source occurrence")
    first = body.find(quote)
    if first < 0 or first >= expected[0] or first + len(quote) > expected[0]:
        raise ValueError("fixture needs an earlier disjoint decoy occurrence")
    def quoted_style(attributes: dict[str, str]) -> bool:
        return attributes.get("weight") == "700" and attributes.get("underline") == "single"
    if quoted_style(receipt.first_style) or not quoted_style(receipt.second_style):
        raise ValueError("quote styling missing or attached to decoy")
    if receipt.second_run != expected:
        raise ValueError("quote styling must cover precisely the expected occurrence")
