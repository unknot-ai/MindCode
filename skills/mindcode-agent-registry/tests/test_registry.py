import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1] / 'scripts'
sys.path.insert(0, str(SCRIPTS))
import registry


class RegistryTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.path = self.root / 'memory' / 'agents.json'
        self.env = os.environ.copy()
        for variable in ['MINDCODE_AGENT_ID', *registry.ENVIRONMENT_FIELDS.values()]:
            self.env.pop(variable, None)
        self.identity = {
            'agentKind': 'main',
            'sessionId': 'ses-first',
            'workspace': str(self.root / 'workspace'),
            'configDir': str(self.root / 'custom-config'),
            'dataDir': str(self.root / 'custom-data'),
        }
        self.identity_file = self.root / 'identity.json'
        self.write_identity(self.identity)

    def write_identity(self, identity):
        self.identity_file.write_text(json.dumps(identity), encoding='utf-8')

    def command(self, *args):
        return [sys.executable, '-B', str(SCRIPTS / 'registry.py'),
                '--registry', str(self.path), *args]

    def cli(self, *args, code=0, env=None):
        result = subprocess.run(self.command(*args), capture_output=True, text=True, timeout=10,
                                env=self.env if env is None else env)
        self.assertEqual(result.returncode, code, result.stderr)
        if code:
            self.assertEqual(result.stdout, '')
            self.assertTrue(result.stderr)
            return result
        self.assertEqual(result.stderr, '')
        return json.loads(result.stdout)

    def register(self, name='训练', **kwargs):
        return self.cli('register', name, '--identity-file', str(self.identity_file), **kwargs)

    def current_env(self, identity=None):
        identity = self.identity if identity is None else identity
        return {**self.env, 'MINDCODE_AGENT_ID': 'main',
                **{variable: identity[key] for key, variable in registry.ENVIRONMENT_FIELDS.items()}}

    def test_current_session_registration_needs_no_identity_file(self):
        self.identity_file.unlink()
        expected = {'name': '训练', 'description': '实验分析',
                    **{key: self.identity[key] for key in registry.ADDRESS_FIELDS}}
        result = self.cli('register', '训练', '--description', '实验分析', env=self.current_env())
        self.assertEqual(result, expected)
        before = self.path.read_bytes()
        self.assertEqual(self.cli('register', '训练', env=self.current_env()), expected)
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(self.cli('resolve', '训练'), expected)

    def test_incomplete_or_child_environment_fails_before_writing(self):
        valid = self.current_env()
        invalid = [self.env, {**valid, 'MINDCODE_AGENT_ID': 'a1'},
                   {**valid, 'MINDCODE_SESSION_ID': '../other'},
                   {**valid, 'MINDCODE_WORKSPACE': 'relative'},
                   {**valid, 'MINDCODE_CONFIG_DIR': 'relative'},
                   {**valid, 'MINDCODE_DATA_DIR': 'relative'}]
        for variable in ['MINDCODE_AGENT_ID', *registry.ENVIRONMENT_FIELDS.values()]:
            invalid.extend([{key: value for key, value in valid.items() if key != variable},
                            {**valid, variable: ''}])
        for env in invalid:
            with self.subTest(identity={k: v for k, v in env.items() if k.startswith('MINDCODE_')}):
                self.cli('register', '训练', env=env, code=1)
                self.assertFalse(self.path.parent.exists())
        self.register()
        before = self.path.read_bytes()
        self.cli('replace', '训练', env=self.env, code=1)
        self.assertEqual(self.path.read_bytes(), before)

    def test_explicit_identity_never_merges_with_or_falls_back_to_environment(self):
        other = {**self.identity, 'sessionId': 'ses-current', 'dataDir': '/another-data'}
        result = self.register(env=self.current_env(other))
        self.assertEqual(result['sessionId'], self.identity['sessionId'])
        self.assertEqual(result['dataDir'], self.identity['dataDir'])
        before = self.path.read_bytes()
        self.write_identity({key: value for key, value in self.identity.items() if key != 'dataDir'})
        self.cli('replace', '训练', '--identity-file', str(self.identity_file),
                 env=self.current_env(other), code=1)
        self.identity_file.unlink()
        self.register(env=self.current_env(other), code=1)
        self.assertEqual(self.path.read_bytes(), before)

    def test_current_session_conflict_and_explicit_rebind(self):
        self.cli('register', '训练', '--description', '保留说明', env=self.current_env())
        before = self.path.read_bytes()
        other = self.current_env({**self.identity, 'sessionId': 'ses-second'})
        self.cli('register', '训练', env=other, code=1)
        self.assertEqual(self.path.read_bytes(), before)
        result = self.cli('replace', '训练', env=other)
        self.assertEqual(result['sessionId'], 'ses-second')
        self.assertEqual(result['description'], '保留说明')
        self.cli('replace', 'unknown', env=other, code=1)

    def test_parallel_current_sessions_keep_their_own_addresses(self):
        workers = []
        for index in range(12):
            identity = {**self.identity, 'sessionId': f'ses-{index}'}
            worker = subprocess.Popen(self.command('register', f'agent-{index}'),
                env=self.current_env(identity), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            workers.append(worker)
        for worker in workers:
            try:
                stdout, stderr = worker.communicate(timeout=15)
            finally:
                if worker.poll() is None:
                    worker.kill()
                    worker.communicate()
            self.assertEqual(worker.returncode, 0, stderr)
            self.assertIn('sessionId', json.loads(stdout))
        entries = self.cli('list')['agents']
        self.assertEqual({name: entry['sessionId'] for name, entry in entries.items()},
                         {f'agent-{i}': f'ses-{i}' for i in range(12)})

    def test_reading_unknown_names_does_not_create_registry(self):
        self.assertEqual(self.cli('list'), {'agents': {}})
        self.cli('resolve', 'missing', code=1)
        self.assertFalse(self.path.parent.exists())

    def test_registration_preserves_full_address_and_is_idempotent(self):
        registered = self.cli('register', ' 训练 ', '--identity-file', str(self.identity_file),
                              '--description', '实验分析')
        self.assertEqual(registered, {'name': '训练', 'description': '实验分析',
                                     **{k: self.identity[k] for k in registry.ADDRESS_FIELDS}})
        before = self.path.read_bytes()
        self.assertEqual(self.register(), registered)
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(self.cli('resolve', ' 训练 '), registered)
        updated = self.cli('register', '训练', '--identity-file', str(self.identity_file),
                           '--description', '新说明')
        self.assertEqual(updated['description'], '新说明')
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)

    def test_conflicts_require_explicit_atomic_replacement(self):
        self.register()
        before = self.path.read_bytes()
        for field, value in [('sessionId', 'ses-second'), ('workspace', '/another-workspace'),
                             ('configDir', '/another-config'), ('dataDir', '/another-data')]:
            with self.subTest(field=field):
                self.write_identity({**self.identity, field: value})
                self.register(code=1)
                self.assertEqual(self.path.read_bytes(), before)
        replaced = self.cli('replace', '训练', '--identity-file', str(self.identity_file))
        self.assertEqual(replaced['dataDir'], '/another-data')
        self.cli('replace', 'missing', '--identity-file', str(self.identity_file), code=1)
        self.assertEqual(self.cli('resolve', '训练'), replaced)

    def test_unregister_only_removes_the_selected_name(self):
        self.register('one')
        self.register('two')
        self.assertEqual(self.cli('unregister', 'one'), {'removed': 'one'})
        self.assertEqual(set(self.cli('list')['agents']), {'two'})
        self.cli('unregister', 'one', code=1)
        self.assertEqual(json.loads(self.identity_file.read_text()), self.identity)

    def test_invalid_identity_does_not_change_existing_registry(self):
        self.register()
        before = self.path.read_bytes()
        invalid = [None, [], {}, {'result': self.identity},
                   {**self.identity, 'agentKind': 'child'},
                   {**self.identity, 'sessionId': '../other'},
                   {**self.identity, 'workspace': 'relative'},
                   {**self.identity, 'dataDir': None},
                   {**self.identity, 'configDir': '/bad\0path'},
                   {**self.identity, 'credential': 'not-an-address-field'}]
        for identity in invalid:
            with self.subTest(identity=identity):
                self.write_identity(identity)
                self.register('invalid', code=1)
                self.assertEqual(self.path.read_bytes(), before)
        self.identity_file.write_text('{"agentKind":"main","agentKind":"child"}')
        self.register('invalid', code=1)
        self.assertEqual(self.path.read_bytes(), before)

    def test_corrupt_registry_is_never_replaced(self):
        self.path.parent.mkdir()
        for broken in [b'{', b'[]', b'\xff', b'{"x":{},"x":{}}', b'{"x":{}}']:
            with self.subTest(broken=broken):
                self.path.write_bytes(broken)
                self.cli('list', code=1)
                self.register(code=1)
                self.assertEqual(self.path.read_bytes(), broken)

    def test_failed_replace_keeps_original_and_removes_temporary_file(self):
        self.register()
        before = self.path.read_bytes()
        self.write_identity({**self.identity, 'sessionId': 'ses-second'})
        args = argparse.Namespace(registry=self.path, operation='replace', name='训练',
                                  identity_file=self.identity_file, description=None)
        with patch.object(registry.os, 'replace', side_effect=OSError('replace failed')):
            with self.assertRaisesRegex(OSError, 'replace failed'):
                registry.run(args)
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(list(self.path.parent.glob('*.tmp')), [])

    def test_names_are_literal_and_blank_names_are_rejected(self):
        name = '训练; $(touch never-created)'
        self.register(name)
        self.assertEqual(self.cli('resolve', name)['name'], name)
        self.register('  ', code=2)
        self.cli('resolve', '训练', code=1)


if __name__ == '__main__':
    unittest.main()
