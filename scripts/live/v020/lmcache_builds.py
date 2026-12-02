"""Refuse historical qualification builds until their patches are regenerated."""
import argparse
from pathlib import Path


REGENERATION_REQUIRED = (
    'LC12/LC18 qualification patch regeneration required against current main: '
    'retain the historical patches unchanged; require zero-fuzz source-copy '
    'receipts before enabling builds or accepting qualification binaries'
)


def prepare(source, destination, patch):
    # Refuse before reading/copying a source tree or invoking patch/build tools.
    raise RuntimeError(REGENERATION_REQUIRED)


def selected_builds(selection, unified):
    from v020 import select_rows
    select_rows(selection)
    # Both historical variants are blocked; selection installs/builds nothing.
    return []


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', type=Path, required=True)
    parser.add_argument('--root', type=Path, required=True)
    parser.add_argument('--only', default='all')
    parser.add_argument('--unified', action='store_true')
    args = parser.parse_args()
    from v020 import select_rows
    selected = {row['id'] for row in select_rows(args.only)}
    if selected & {'LC12', 'LC18'}:
        raise SystemExit(REGENERATION_REQUIRED)


if __name__ == '__main__':
    main()
