#!/usr/bin/env python3
"""Validate compact uninstall consent without copying an engine's path list."""
import argparse
import json
from pathlib import Path
import re


def summary(value):
    if 'result' in value and isinstance(value['result'], dict):
        value = value['result']
    for key in ('digest', 'inventory_sha256'):
        if not isinstance(value.get(key), str) or not re.fullmatch(r'(?:sha256:)?[0-9a-f]{64}', value[key]):
            raise ValueError('Uninstall preview lacks its bound ' + key)
    if not isinstance(value.get('entry_count'), int) or value['entry_count'] < 1:
        raise ValueError('Uninstall preview lacks a nonempty inventory count')
    if not isinstance(value.get('total_bytes'), int) or value['total_bytes'] < 0:
        raise ValueError('Uninstall preview lacks its byte count')
    return {key: value.get(key) for key in ('digest', 'inventory_sha256', 'entry_count', 'total_bytes',
                                           'top_level_directories', 'top_level_directory_count', 'receipt_sha256')}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('preview', type=Path)
    options = parser.parse_args()
    print(json.dumps(summary(json.loads(options.preview.read_text())), sort_keys=True))
