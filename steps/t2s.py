"""OpenCC traditional-to-simplified Chinese conversion, called by video-fetch.

Usage: python3 -I t2s.py <in_json> <out_json>
Reads a JSON array of strings and writes the same array converted with OpenCC t2s.
"""

import json
import sys

PERMANENT = 20


def t2s(in_json: str) -> list[str]:
    """Every string of the array in simplified characters; anything else is refused."""
    import opencc

    with open(in_json, encoding="utf-8") as f:
        texts = json.load(f)
    if not isinstance(texts, list) or not all(isinstance(t, str) for t in texts):
        raise ValueError("t2s takes a JSON array of strings")
    convert = opencc.OpenCC("t2s").convert
    return [convert(text) for text in texts]


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("usage: t2s.py <in_json> <out_json>", file=sys.stderr)
        return PERMANENT
    source, out_json = argv[1:]
    try:
        output = t2s(source)
        with open(out_json, "w", encoding="utf-8") as f:
            json.dump(output, f, ensure_ascii=False)
    except Exception as err:
        print(f"t2s: {type(err).__name__}: {err}", file=sys.stderr)
        return PERMANENT
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
