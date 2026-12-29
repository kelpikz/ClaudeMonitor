"""Copy the `icu_segmenter_data` crate into rust/vendor with its word lists left empty.

Slint always asks for the word lists that split Thai, Khmer, Lao, Burmese, and Chinese or
Japanese text into words. They add 3 MB to the executable. ICU4X accepts a missing list: a run
in one of these scripts then stays in one piece.

Run it again when Cargo.lock moves to a new version:
    uv run python tools/slim_icu_segmenter_data.py <path to the crate in the cargo registry>
"""

import re
import shutil
import sys
from pathlib import Path

VENDORED_CRATE = Path(__file__).parent.parent / "rust" / "vendor" / "icu_segmenter_data"
KEPT_ENTRIES = ("Cargo.toml", "LICENSE", "build.rs", "src", "data")
WORD_LISTS = (
    "segmenter_dictionary_auto_v2",
    "segmenter_dictionary_extended_v2",
    "segmenter_lstm_auto_v1",
)


def empty_word_list(source: str) -> str:
    """Return a generated data macro with no names in its index and no values."""
    source, tries = re.subn(r'(\bstore ?: ?)b"(?:[^"\\]|\\.)*"', r'\1b""', source, count=1)
    source, values = re.subn(
        r"(:: ?DataStruct\] ?= ?& ?)\[.*?\] ?;(\s*unsafe \{ ?icu_provider)",
        r"\1[];\2",
        source,
        count=1,
        flags=re.DOTALL,
    )
    if (tries, values) != (1, 1):
        raise ValueError("the layout of the generated data changed")
    # The header states the size of the data that is now gone.
    return re.sub(r"^/// \* \d+B.*\n", "", source, flags=re.MULTILINE)


def copy_slim_crate(original: Path, destination: Path) -> None:
    """Replace `destination` with `original`, and empty each word list."""
    shutil.rmtree(destination, ignore_errors=True)
    destination.mkdir(parents=True)
    for name in KEPT_ENTRIES:
        source = original / name
        copy = shutil.copytree if source.is_dir() else shutil.copyfile
        copy(source, destination / name)
    for name in WORD_LISTS:
        path = destination / "data" / f"{name}.rs.data"
        path.write_text(empty_word_list(path.read_text("utf-8")), "utf-8", newline="\n")


if __name__ == "__main__":
    copy_slim_crate(Path(sys.argv[1]), VENDORED_CRATE)
