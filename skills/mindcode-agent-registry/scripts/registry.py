#!/usr/bin/env python3
"""Manage named MindCode session addresses in ~/.agents/memory."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import sys
import tempfile


ADDRESS_FIELDS = {'sessionId', 'workspace', 'configDir', 'dataDir'}
ENVIRONMENT_FIELDS = {
    'sessionId': 'MINDCODE_SESSION_ID',
    'workspace': 'MINDCODE_WORKSPACE',
    'configDir': 'MINDCODE_CONFIG_DIR',
    'dataDir': 'MINDCODE_DATA_DIR',
}


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError('Duplicate JSON keys; existing data was not changed')
        result[key] = value
    return result


def read_json(path):
    try:
        return json.loads(path.read_text(encoding='utf-8'), object_pairs_hook=unique_object)
    except (UnicodeError, json.JSONDecodeError) as exc:
        raise ValueError('Invalid UTF-8 JSON; existing data was not changed') from exc


def valid_address(entry):
    return (
        isinstance(entry, dict)
        and isinstance(entry.get('sessionId'), str)
        and re.fullmatch(r'[A-Za-z0-9_-]{1,128}', entry['sessionId']) is not None
        and all(
            isinstance(entry.get(key), str)
            and '\0' not in entry[key]
            and Path(entry[key]).is_absolute()
            for key in ('workspace', 'configDir', 'dataDir')
        )
    )


def read_identity(path):
    identity = read_json(path)
    if (not valid_address(identity)
            or set(identity) != ADDRESS_FIELDS | {'agentKind'}
            or identity['agentKind'] != 'main'):
        raise ValueError('Expected a complete main-agent identity: agentKind, sessionId, workspace, configDir and dataDir')
    return {key: identity[key] for key in ADDRESS_FIELDS}


def current_identity():
    if os.environ.get('MINDCODE_AGENT_ID') != 'main':
        raise ValueError('Current-session registration requires a MindCode main-agent command environment')
    missing = [variable for variable in ENVIRONMENT_FIELDS.values() if not os.environ.get(variable)]
    if missing:
        raise ValueError('Current main-session identity is incomplete; missing: ' + ', '.join(missing))
    identity = {key: os.environ[variable] for key, variable in ENVIRONMENT_FIELDS.items()}
    if not valid_address(identity):
        raise ValueError('Current main-session environment must contain a valid Session ID and absolute workspace, config and data paths')
    return identity


def load_registry(path):
    try:
        data = read_json(path)
    except FileNotFoundError:
        return {}
    if not isinstance(data, dict):
        raise ValueError('Registry must be an object; existing data was not changed')
    for name, entry in data.items():
        if (not name.strip() or name != name.strip()
                or not valid_address(entry)
                or set(entry) - ADDRESS_FIELDS - {'description'}
                or 'description' in entry and not isinstance(entry['description'], str)):
            raise ValueError('Registry has an invalid or incomplete entry; existing data was not changed')
    return data


def save_registry(path, data):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8', dir=path.parent,
                prefix=path.name + '.', suffix='.tmp', delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(data, stream, ensure_ascii=False, indent=2, sort_keys=True)
            stream.write('\n')
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def run(args):
    path = args.registry
    name = args.name.strip() if hasattr(args, 'name') else None
    if args.operation in {'list', 'resolve'}:
        entries = load_registry(path)
        if args.operation == 'list':
            return {'agents': entries}
        if name not in entries:
            raise ValueError('Unknown registered name; no target was selected')
        return {'name': name, **entries[name]}

    identity = None
    if args.operation in {'register', 'replace'}:
        identity = read_identity(args.identity_file) if args.identity_file is not None else current_identity()
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    with path.with_suffix('.lock').open('a', encoding='utf-8') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        entries = load_registry(path)
        previous = entries.get(name)
        if args.operation in {'unregister', 'replace'} and previous is None:
            raise ValueError('Unknown registered name; existing registrations were not changed')
        if args.operation == 'unregister':
            del entries[name]
            result = {'removed': name}
        else:
            if (previous is not None and args.operation == 'register'
                    and any(previous[key] != identity[key] for key in ADDRESS_FIELDS)):
                raise ValueError('Name already belongs to another address; use replace only for an intended rebind')
            entry = dict(identity)
            if previous is not None and 'description' in previous:
                entry['description'] = previous['description']
            if args.description is not None:
                entry['description'] = args.description
            entries[name] = entry
            result = {'name': name, **entry}
        save_registry(path, entries)
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--registry', type=Path,
        default=Path.home() / '.agents' / 'memory' / 'mindcode-agents.json',
        help='registry file; defaults to ~/.agents/memory/mindcode-agents.json')
    operations = parser.add_subparsers(dest='operation', required=True)
    for operation in ('register', 'replace'):
        register = operations.add_parser(operation, help=(
            'register a new name or update the same address' if operation == 'register'
            else 'atomically rebind an existing name to a new address'))
        register.add_argument('name')
        register.add_argument('--identity-file', type=Path,
            help='use an explicitly confirmed main-session identity JSON instead of the current MindCode command environment')
        register.add_argument('--description', help='optional user-provided description')
    operations.add_parser('list', help='list registered names and addresses')
    operations.add_parser('resolve', help='resolve one exact registered name').add_argument('name')
    operations.add_parser('unregister', help='remove a name without changing its session').add_argument('name')
    args = parser.parse_args()
    if hasattr(args, 'name') and not args.name.strip():
        parser.error('name must not be blank')
    try:
        print(json.dumps(run(args), ensure_ascii=False), flush=True)
        return 0
    except (OSError, ValueError) as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
