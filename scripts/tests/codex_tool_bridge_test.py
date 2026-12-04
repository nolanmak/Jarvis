"""Provider-independent tool policy contracts; synthetic data only."""
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    'bridge', Path(__file__).parents[1] / 'codex-tool-bridge.py')
bridge = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bridge)

# Tests that run commands or render PDFs go through the kernel sandbox. A host
# that cannot enforce it (kernels older than Linux 6.12, no libseccomp, no
# Poppler) skips them with the reason, or fails them in CI, where
# REQUIRE_ENFORCEABLE_SANDBOX=1. Tests that admit a build session also need the
# Linux ext4 formatter behind the cache image (#3175).
CAPABILITIES_SPEC = importlib.util.spec_from_file_location(
    'host_capabilities', Path(__file__).with_name('host_capabilities.py'))
capabilities = importlib.util.module_from_spec(CAPABILITIES_SPEC)
CAPABILITIES_SPEC.loader.exec_module(capabilities)
SANDBOX_UNAVAILABLE = capabilities.sandbox_unavailable_reason()
POPPLER_UNAVAILABLE = capabilities.poppler_unavailable_reason()
BUILD_CACHE_UNAVAILABLE = capabilities.build_cache_unavailable_reason()
requires_sandbox = capabilities.requirement(SANDBOX_UNAVAILABLE)
requires_poppler = capabilities.requirement(POPPLER_UNAVAILABLE)
requires_build_cache = capabilities.requirement(BUILD_CACHE_UNAVAILABLE)


class FilteredEnvInputTests(unittest.TestCase):
    def test_real_embedded_schema_compiles_after_source_filtering(self):
        import os
        import shutil
        import uuid
        wrapper = os.environ.get('AUGMENTAGENT_TEST_CARGO_WRAPPER')
        if not wrapper and os.environ.get('GITHUB_ACTIONS') != 'true':
            self.skipTest('local Rust fixture requires AUGMENTAGENT_TEST_CARGO_WRAPPER')
        runner = [wrapper] if wrapper else [shutil.which('cargo') or 'cargo']
        repo = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory(prefix='autoship-env-input-') as temporary:
            base = Path(temporary)
            work = base / 'work'
            crate = work / 'crates/augmentagent-cli'
            source = crate / 'src'
            source.mkdir(parents=True)
            nonce = uuid.uuid4().hex
            package = 'autoship-env-input-probe-' + nonce
            (crate / 'Cargo.toml').write_text(
                '[package]\nname="' + package + '"\nversion="0.0.0"\nedition="2021"\n[workspace]\n')
            module = repo / 'crates/augmentagent-cli/src/env_key_snapshot.rs'
            (source / module.name).write_bytes(module.read_bytes())
            asset = repo / 'crates/augmentagent-cli/src/env_keys.txt'
            if asset.exists():
                (source / asset.name).write_bytes(asset.read_bytes())
            (source / 'lib.rs').write_text("""
mod env_key_snapshot;
pub fn fallback_schema() -> &'static str { env_key_snapshot::EMBEDDED_DOTENV_EXAMPLE }
#[test]
fn real_fallback_has_canonical_keys() {
    let keys = fallback_schema();
    assert!(keys.contains("GROQ_API_KEY="));
    assert!(keys.contains("DISCORD_BOT_TOKEN="));
    assert!(keys.contains("DASHBOARD_PORT="));
}
""")
            (work / '.env.example').write_text(
                'GROQ_API_KEY=\nDISCORD_BOT_TOKEN=\nDASHBOARD_PORT=\n')
            (work / '.env').write_text('SYNTHETIC_PRIVATE=not-for-the-source-view\n')
            (work / '.env.local').write_text('SYNTHETIC_LOCAL=not-for-the-source-view\n')
            environment = dict(os.environ, CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0')
            def compile_fixture(directory):
                return subprocess.run(
                    [*runner, 'test', '--lib', '--offline', '--manifest-path',
                     str(directory / 'crates/augmentagent-cli/Cargo.toml')],
                    cwd=repo, env=environment, capture_output=True, text=True)
            # Different package identities force both real Rust compilations;
            # the registered local target stays shared and owned by this worktree.
            control = base / 'control'
            shutil.copytree(work, control)
            manifest = control / 'crates/augmentagent-cli/Cargo.toml'
            manifest.write_text(manifest.read_text().replace(package, 'autoship-env-control-' + nonce))
            complete = compile_fixture(control)
            self.assertEqual(complete.returncode, 0,
                             'full-source control must compile before diagnosing filtering:\n' + complete.stderr)
            policy = bridge.Policy({'cwd': str(work), 'read_roots': [str(work)],
                                    'write_roots': [], 'allowed_tools': ['Read']})
            try:
                snapshot = bridge.BuildSnapshot(policy, base / 'snapshot')
                self.assertFalse((snapshot.root / '.env').exists())
                self.assertFalse((snapshot.root / '.env.local').exists())
                self.assertFalse((snapshot.root / '.env.example').exists())
                filtered = compile_fixture(snapshot.root)
                self.assertEqual(filtered.returncode, 0,
                                 'real embedded schema cannot compile in the filtered source view:\n'
                                 + filtered.stderr)
            finally:
                policy.close()


class ToolPolicyTests(unittest.TestCase):
    def setUp(self):
        # Every policy owns session resources, including when an assertion or
        # command fails. Do not rely on GC or leave sparse image reservations
        # behind between real VM regression cases.
        from unittest.mock import patch
        original = bridge.Policy.__init__
        def tracked(policy, *args, **kwargs):
            original(policy, *args, **kwargs)
            self.addCleanup(policy.close)
        tracker = patch.object(bridge.Policy, '__init__', tracked)
        tracker.start()
        self.addCleanup(tracker.stop)
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'workspace'
        self.root.mkdir()
        self.outside = Path(self.temp.name) / 'outside.txt'
        self.outside.write_text('SYNTHETIC_PRIVATE')
        self.policy = bridge.Policy({
            'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)],
            'allowed_tools': ['Read', 'Write', 'Edit', 'Glob', 'Grep',
                              'Bash(printf *)', 'Bash(git status*)'],
        })

    def test_literal_file_and_directory_grants_never_grant_worktree_root(self):
        allowed = self.root / 'allowed.rs'
        allowed.write_text('old')
        pinned = self.root / 'verifier.rs'
        pinned.write_text('PINNED')
        directory = self.root / 'implementation'
        directory.mkdir()
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(directory)], 'write_files': [str(allowed)],
            'allowed_tools': ['Read', 'Write', 'Edit'], 'autoship_in_place_writes': True})
        policy.edit('allowed.rs', 'old', 'new')
        policy.write('implementation/new.rs', 'implementation')
        for path in ['verifier.rs', 'sibling.rs', '.git/config', '.env', '../outside.txt']:
            with self.assertRaises(bridge.Denied):
                policy.write(path, 'forbidden')
        self.assertEqual(allowed.read_text(), 'new')
        self.assertEqual(pinned.read_text(), 'PINNED')
        self.assertEqual((directory / 'new.rs').read_text(), 'implementation')

    def test_autoship_in_place_write_preserves_inode_and_refuses_links(self):
        import os
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Edit'],
            'autoship_in_place_writes': True})
        target = self.root / 'admitted.rs'
        target.write_text('fn old() {}')
        inode = target.stat().st_ino
        policy.edit('admitted.rs', 'old', 'fixed')
        self.assertEqual(target.stat().st_ino, inode)
        self.assertEqual(target.read_text(), 'fn fixed() {}')
        policy.write('new.rs', 'fn added() {}')
        self.assertEqual((self.root / 'new.rs').read_text(), 'fn added() {}')
        (self.root / 'symlink.rs').symlink_to(self.outside)
        os.link(self.outside, self.root / 'hardlink.rs')
        for name in ['symlink.rs', 'hardlink.rs', '.env', '../outside.txt']:
            with self.assertRaises((bridge.Denied, OSError)):
                policy.write(name, 'must not land')
        self.assertEqual(self.outside.read_text(), 'SYNTHETIC_PRIVATE')

    def test_read_write_edit_roundtrip(self):
        self.policy.write('note.md', 'alpha\nbeta\n')
        self.assertEqual(self.policy.read('note.md'), 'alpha\nbeta\n')
        self.policy.edit('note.md', 'beta', 'gamma')
        self.assertEqual(self.policy.read('note.md'), 'alpha\ngamma\n')

    def test_repeated_protocol_call_id_cannot_repeat_or_change_a_write(self):
        server = bridge.Server(self.policy)
        original_write = self.policy.write
        writes = []

        def counted_write(path, content):
            writes.append((path, content))
            return original_write(path, content)

        self.policy.write = counted_write
        request = {'jsonrpc': '2.0', 'id': 41, 'method': 'tools/call',
                   'params': {'name': 'Write', 'arguments': {
                       'file_path': 'note.md', 'content': 'first'}}}

        def send(value):
            return json.loads(bridge.safe_dispatch(server, json.dumps(value).encode() + b'\n'))

        first = send(request)
        replay = send(request)
        changed = send({**request, 'params': {'name': 'Write', 'arguments': {
            'file_path': 'note.md', 'content': 'changed'}}})
        self.assertEqual(replay, first)
        self.assertEqual(changed['error']['code'], -32600)
        self.assertEqual(writes, [('note.md', 'first')])
        self.assertEqual((self.root / 'note.md').read_text(), 'first')

    def test_lost_tool_reply_requires_inspection_without_replaying_the_write(self):
        server = bridge.Server(self.policy)
        original_dispatch = server.dispatch
        calls = []

        def lost_reply(request):
            calls.append(request['id'])
            original_dispatch(request)
            raise LookupError('synthetic reply lost after write')

        server.dispatch = lost_reply
        request = {'jsonrpc': '2.0', 'id': 42, 'method': 'tools/call',
                   'params': {'name': 'Write', 'arguments': {
                       'file_path': 'note.md', 'content': 'written once'}}}
        line = json.dumps(request).encode() + b'\n'
        first = json.loads(bridge.safe_dispatch(server, line))
        replay = json.loads(bridge.safe_dispatch(server, line))
        self.assertEqual(first['error']['code'], -32603)
        self.assertTrue(replay['result']['isError'])
        self.assertIn('uncertain', replay['result']['content'][0]['text'])
        self.assertEqual(calls, [42])
        self.assertEqual((self.root / 'note.md').read_text(), 'written once')

    def test_receipt_limit_still_allows_fresh_reconciliation_reads(self):
        (self.root / 'note.md').write_text('known state')
        server = bridge.Server(self.policy)
        server.call_receipts = {(int, index): (b'synthetic', '{}') for index in range(1024)}

        def send(identifier, name, arguments):
            request = {'jsonrpc': '2.0', 'id': identifier, 'method': 'tools/call',
                       'params': {'name': name, 'arguments': arguments}}
            return json.loads(bridge.safe_dispatch(server, json.dumps(request).encode() + b'\n'))

        read = send(1025, 'Read', {'file_path': 'note.md'})
        self.assertIn('known state', read['result']['content'][0]['text'])
        self.assertEqual(send(1026, 'Write', {'file_path': 'note.md', 'content': 'changed'})['error']['code'], -32000)
        self.assertEqual((self.root / 'note.md').read_text(), 'known state')
        self.assertEqual(len(server.call_receipts), 1024)

    def test_gmail_attachment_download_cannot_bypass_mutation_receipt_limit(self):
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)],
            'allowed_tools': ['Bash(augmentagent gmail get-attachment *)']})
        server = bridge.Server(policy)
        server.call_receipts = {(int, index): (b'synthetic', '{}') for index in range(1024)}
        executed = []
        server.dispatch = lambda request: executed.append(request) or {'content': []}
        for index, suffix in enumerate(('', ' --out '+str(self.root / 'attachment.pdf'))):
            request = {'jsonrpc': '2.0', 'id': 2000 + index, 'method': 'tools/call',
                'params': {'name': 'Bash', 'arguments': {'command':
                    'augmentagent gmail get-attachment --message-id synthetic'+suffix}}}
            response = json.loads(bridge.safe_dispatch(server, json.dumps(request).encode()+b'\n'))
            self.assertEqual(response['error']['code'], -32000)
        self.assertEqual(executed, [])

    def test_scoped_image_read_returns_original_bytes_as_mcp_image(self):
        import base64
        # Synthetic eight-pixel-square PNG; no private fixture assets.
        original = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEElEQVR4nGNgYPiPAw0pCQCpcD/BFMrqcwAAAABJRU5ErkJggg==')
        (self.root / 'pixel.png').write_bytes(original)
        server = bridge.Server(self.policy)
        response = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Read', 'arguments': {'file_path': 'pixel.png'}}})
        self.assertFalse(response.get('isError', False))
        self.assertEqual(response['content'][0]['type'], 'image')
        self.assertEqual(response['content'][0]['mimeType'], 'image/png')
        self.assertEqual(base64.b64decode(response['content'][0]['data']), original)
        self.assertEqual((self.root / 'pixel.png').read_bytes(), original)

    @requires_sandbox
    @requires_poppler
    def test_pdf_read_renders_selected_pages_and_preserves_original(self):
        import base64
        original = (Path(__file__).parent / 'fixtures/scoped-document.pdf').read_bytes()
        (self.root / 'document.pdf').write_bytes(original)
        server = bridge.Server(self.policy)
        result = server.call('Read', {'file_path': 'document.pdf', 'pages': '2'})
        self.assertIn('Page 2 of 2', result['content'][0]['text'])
        self.assertEqual(len(result['content']), 2)
        self.assertEqual(result['content'][1]['type'], 'image')
        self.assertTrue(base64.b64decode(result['content'][1]['data']).startswith(b'\x89PNG\r\n\x1a\n'))
        self.assertEqual((self.root / 'document.pdf').read_bytes(), original)
        result = server.call('Read', {'file_path': 'document.pdf'})
        self.assertEqual(len(result['content']), 4)

    def test_pdf_page_ranges_reject_invalid_or_excessive_requests(self):
        original = (Path(__file__).parent / 'fixtures/scoped-document.pdf').read_bytes()
        (self.root / 'document.pdf').write_bytes(original)
        server = bridge.Server(self.policy)
        for pages in ('0', '2-1', '1-21', '1,2', '1-999999999', '3'):
            with self.subTest(pages=pages), self.assertRaises(bridge.Denied):
                server.call('Read', {'file_path': 'document.pdf', 'pages': pages})
        with self.assertRaises(bridge.Denied):
            server.call('Read', {'file_path': 'document.pdf', 'offset': 1})
        self.policy.write('text.txt', 'synthetic')
        with self.assertRaises(bridge.Denied):
            server.call('Read', {'file_path': 'text.txt', 'pages': '1'})

    def test_image_read_keeps_file_scope_and_rejects_text_line_arguments(self):
        (self.root / 'image.png').write_bytes(b'\x89PNG\r\n\x1a\nSYNTHETIC')
        server = bridge.Server(self.policy)
        with self.assertRaises(bridge.Denied):
            server.call('Read', {'file_path': 'image.png', 'offset': 1})
        (self.root / 'image-escape.png').symlink_to(self.outside)
        with self.assertRaises(bridge.Denied):
            server.call('Read', {'file_path': 'image-escape.png'})

    def test_file_tool_schema_supports_narrow_reads_searches_and_replace_all(self):
        server=bridge.Server(self.policy)
        self.policy.write('notes/source.txt','first\nSYNTHETIC needle\nlast\n')
        self.policy.write('unrelated.txt','needle elsewhere\n')
        self.assertEqual(server.call('Read',{'file_path':'notes/source.txt','offset':2,'limit':1}),
                         'SYNTHETIC needle\n')
        hits=json.loads(server.call('Grep',{'pattern':'synthetic','path':'notes/source.txt','ignore_case':True}))
        self.assertEqual(len(hits),1)
        self.assertEqual(hits[0]['line'],2)
        self.assertEqual(json.loads(server.call('Glob',{'pattern':'*.txt','path':'notes'})),['source.txt'])
        self.policy.write('repeat.txt','old old')
        server.call('Edit',{'file_path':'repeat.txt','old_string':'old','new_string':'new','replace_all':True})
        self.assertEqual(self.policy.read('repeat.txt'),'new new')
        schemas={tool['name']:tool['inputSchema'] for tool in server.tools()}
        self.assertEqual(schemas['Read']['required'],['file_path'])
        self.assertIn('timeout',schemas['Bash']['properties'])

    def test_file_tool_optional_arguments_are_validated_before_execution(self):
        server=bridge.Server(self.policy)
        self.policy.write('note.txt','before')
        for arguments in [
            {'file_path':'note.txt','offset':0},
            {'file_path':'note.txt','limit':True},
            {'file_path':'note.txt','unknown':'ignored input'},
        ]:
            with self.subTest(arguments=arguments), self.assertRaises(bridge.Denied):
                server.call('Read',arguments)
        with self.assertRaises(bridge.Denied):
            server.call('Grep',{'pattern':'x','path':str(self.outside)})

    def test_nested_write_search_and_glob_exclude_secret_paths(self):
        self.policy.write('notes/project.md', 'synthetic project needle')
        (self.root / '.env').write_text('needle SECRET')
        (self.root / 'escape.md').symlink_to(self.outside)
        self.assertEqual(self.policy.glob('**/*.md'), ['notes/project.md'])
        hits = self.policy.grep('needle')
        self.assertEqual(len(hits), 1)
        self.assertEqual(hits[0]['path'], 'notes/project.md')
        self.assertEqual(hits[0]['line'], 1)

    def test_original_guard_denial_and_crash_both_block_tool_execution(self):
        hook = Path(self.temp.name) / 'guard.py'
        for program in ["raise RuntimeError('synthetic crash')",
                        "print('{\"decision\":\"block\"}')",
                        "print('malformed JSON')"]:
            hook.write_text(program)
            policy = bridge.Policy({
                'cwd': str(self.root), 'read_roots': [str(self.root)],
                'write_roots': [str(self.root)], 'allowed_tools': ['Write'],
                'settings': {'hooks': {'PreToolUse': [{'matcher': 'Write', 'hooks': [
                    {'type': 'command', 'command': f'{sys.executable} {hook}'}]}]}}})
            with self.subTest(program=program), self.assertRaises(bridge.Denied):
                bridge.Server(policy).call('Write', {'file_path': 'blocked.txt', 'content': 'bad'})
            self.assertFalse((self.root / 'blocked.txt').exists())

    def test_unknown_hook_event_cannot_be_silently_ignored(self):
        with self.assertRaises(bridge.Denied):
            bridge.Policy({'cwd': str(self.root), 'allowed_tools': [],
                           'settings': {'hooks': {'FutureEvent': []}}})

    def test_unimplemented_local_tools_fail_readiness_instead_of_disappearing(self):
        for tool in ('LS', 'NotebookEdit'):
            with self.subTest(tool=tool), self.assertRaisesRegex(bridge.Denied, 'unsupported local tool'):
                policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
                                        'allowed_tools': [tool]})
                bridge.Server(policy).tools()

    def test_readonly_profile_cannot_write_or_edit(self):
        p = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
                           'write_roots': [], 'allowed_tools': ['Read']})
        with self.assertRaises(bridge.Denied):
            p.write('bad.txt', 'bad')
        self.assertFalse((self.root / 'bad.txt').exists())

    def test_scope_guard_resolves_paths_without_gnu_readlink_m(self):
        import os
        import shutil
        guard = Path(SPEC.origin).with_name('aa-wiki-scope-guard.sh')
        shim = Path(self.temp.name) / 'bin'
        shim.mkdir()
        executable = shim / 'readlink'
        executable.write_text('#!/bin/sh\nif [ "$1" = "-m" ]; then exit 1; fi\nexec ' + shutil.which('readlink') + ' "$@"\n')
        executable.chmod(0o700)
        alias = Path(self.temp.name) / 'alias'
        alias.symlink_to(self.root, target_is_directory=True)
        (self.root / 'note.txt').write_text('SYNTHETIC')
        env = dict(os.environ, WIKI_ROOT=str(self.root), PATH=str(shim)+os.pathsep+os.environ['PATH'])
        for tool, key in [('Read','file_path'), ('Write','file_path'), ('Grep','path'), ('Glob','path')]:
            path = alias / 'note.txt' if key == 'file_path' else alias
            run = subprocess.run(['bash', str(guard)], input=json.dumps({'tool_name':tool, 'tool_input':{key:str(path)}}),
                env=env, text=True, capture_output=True, timeout=10)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertFalse(run.stdout.strip(), f'{tool}: {run.stdout}')

    def test_system_alias_discovery_rejects_untrusted_links_and_parent_directories(self):
        import stat
        from types import SimpleNamespace
        from unittest.mock import patch
        def metadata(path):
            return SimpleNamespace(st_uid=0, st_mode=(stat.S_IFDIR | 0o755) if path in ('/', '/private') else (stat.S_IFLNK | 0o777))
        with patch.object(bridge.sys, 'platform', 'darwin'), patch.object(bridge.os, 'lstat', side_effect=metadata), patch.object(bridge.os, 'readlink', side_effect=lambda p: 'private' + p):
            self.assertEqual(bridge.system_path_aliases(), {'/tmp':'/private/tmp', '/var':'/private/var', '/etc':'/private/etc'})
            with patch.object(bridge.os, 'readlink', return_value='/untrusted'):
                self.assertEqual(bridge.system_path_aliases(), {})
            with patch.object(bridge.os, 'lstat', return_value=SimpleNamespace(st_uid=1000, st_mode=stat.S_IFDIR | 0o777)):
                self.assertEqual(bridge.system_path_aliases(), {})
        with patch.object(bridge.sys, 'platform', 'linux'):
            self.assertEqual(bridge.system_path_aliases(), {})

    def test_trusted_system_aliases_allow_scoped_files_but_not_user_symlinks(self):
        from unittest.mock import patch
        alias = Path(self.temp.name) / 'alias'
        alias.symlink_to(self.root, target_is_directory=True)
        with patch.object(bridge, 'system_path_aliases', return_value={str(alias): str(self.root)}):
            policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
                'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Glob', 'Grep']})
        (self.root / 'allowed.txt').write_text('SYNTHETIC_ALLOWED')
        self.assertEqual(policy.read(str(alias / 'allowed.txt')), 'SYNTHETIC_ALLOWED')
        self.root.chmod(0o700)
        with patch.object(bridge, 'system_path_aliases', return_value={str(alias): str(self.root)}):
            attachments = bridge.Policy({'cwd': str(self.root), 'read_roots': [], 'write_roots': [],
                'allowed_tools': ['Read', 'Glob'], 'read_allowances': [{'tools':['Read'],
                'directory':str(alias), 'name_pattern':r'allowed\.txt'}]})
        self.assertEqual(attachments.read(str(alias / 'allowed.txt')), 'SYNTHETIC_ALLOWED')
        self.assertEqual(attachments.read(str(self.root / 'allowed.txt')), 'SYNTHETIC_ALLOWED')
        with self.assertRaises(bridge.Denied):
            attachments.glob('*', str(alias))

        policy.write(str(alias / 'new.txt'), 'SYNTHETIC_NEW')
        self.assertEqual((self.root / 'new.txt').read_text(), 'SYNTHETIC_NEW')
        self.assertIn('allowed.txt', str(policy.glob('*.txt', str(alias))))
        (self.root / 'escape').symlink_to(self.outside)
        with self.assertRaises(bridge.Denied):
            policy.read(str(alias / 'escape'))
        with self.assertRaises(bridge.Denied):
            policy.read(str(alias.parent / 'outside.txt'))

    def test_traversal_absolute_and_symlink_escape_are_denied(self):
        (self.root / 'link').symlink_to(self.outside)
        for name in ['../outside.txt', str(self.outside), 'link']:
            with self.subTest(name=name), self.assertRaises(bridge.Denied):
                self.policy.read(name)
        (self.root / 'dirlink').symlink_to(self.outside.parent, target_is_directory=True)
        with self.assertRaises(bridge.Denied):
            self.policy.write('dirlink/created.txt', 'bad')
        self.assertFalse((self.outside.parent / 'created.txt').exists())

    def test_hard_link_escape_is_denied_for_read_grep_edit_write_and_skipped_by_glob(self):
        import os
        # A pre-existing hard link: a name inside the scope, an inode outside it.
        os.link(self.outside, self.root / 'linked.txt')
        (self.root / 'plain.txt').write_text('SYNTHETIC_PUBLIC\n')
        server = bridge.Server(self.policy)
        with self.assertRaises(bridge.Denied):
            self.policy.read('linked.txt')
        response = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Read', 'arguments': {'file_path': 'linked.txt'}}})
        self.assertTrue(response['isError'])
        self.assertNotIn('SYNTHETIC_PRIVATE', json.dumps(response))
        self.assertEqual(self.policy.grep('SYNTHETIC'), [
            {'path': 'plain.txt', 'line': 1, 'text': 'SYNTHETIC_PUBLIC'}])
        self.assertEqual(self.policy.grep('SYNTHETIC', 'linked.txt'), [])
        self.assertEqual(self.policy.glob('*.txt'), ['plain.txt'])
        for action in (lambda: self.policy.edit('linked.txt', 'PRIVATE', 'CHANGED'),
                       lambda: self.policy.write('linked.txt', 'REPLACED')):
            with self.assertRaises(bridge.Denied):
                action()
        self.assertEqual(self.outside.read_text(), 'SYNTHETIC_PRIVATE')
        self.assertEqual(os.stat(self.root / 'linked.txt').st_nlink, 2)
        # The rule is about the inode, not where the other name lives.
        os.link(self.root / 'plain.txt', self.root / 'alias.txt')
        with self.assertRaises(bridge.Denied):
            self.policy.read('plain.txt')

    @unittest.skipUnless(sys.platform == 'linux', 'command sandbox is Linux-only; refused off Linux (#2750)')
    def test_bridge_and_command_sandbox_share_one_file_verification_helper(self):
        import os
        verifier = bridge.file_verification()
        self.assertEqual(Path(verifier.__file__).resolve(),
                         (Path(bridge.__file__).parent / 'codex-command-sandbox.py').resolve())
        (self.root / 'plain.txt').write_text('SYNTHETIC_PUBLIC\n')
        self.assertEqual(self.policy.read('plain.txt'), 'SYNTHETIC_PUBLIC\n')
        granted = [access for descriptor, access in verifier.source_read_entries([str(self.root)])
                   if access != 1 << 3]
        self.assertEqual(len(granted), 1)
        original = verifier.regular_private_file
        verifier.regular_private_file = lambda info: False
        self.addCleanup(setattr, verifier, 'regular_private_file', original)
        with self.assertRaises(bridge.Denied):
            self.policy.read('plain.txt')
        self.assertEqual(self.policy.glob('*.txt'), [])
        granted = [access for descriptor, access in verifier.source_read_entries([str(self.root)])
                   if access != 1 << 3]
        self.assertEqual(granted, [])

    def test_search_rejects_intermediate_directory_symlinks(self):
        outside_dir = Path(self.temp.name) / 'external'
        (outside_dir / 'nested').mkdir(parents=True)
        (outside_dir / 'nested' / 'private-name.txt').write_text('secret')
        (self.root / 'escape').symlink_to(outside_dir, target_is_directory=True)
        with self.assertRaises(bridge.Denied):
            self.policy.glob('*', 'escape/nested')

    def test_secret_and_control_paths_are_not_tool_readable_or_writable(self):
        for name in ['.env', '.env.local', '.git/config', '.codex/auth.json',
                     '.ssh/id_ed25519', '.claude/settings.json']:
            with self.subTest(name=name), self.assertRaises(bridge.Denied):
                self.policy.write(name, 'SYNTHETIC_SECRET')

    def test_injection_config_files_are_not_model_writable(self):
        # #1078 — instruction/config files a later Claude/Codex call auto-loads
        # (CLAUDE.md, CLAUDE.local.md, .claude, .mcp.json, AGENTS.md) must never
        # be created by a model write, case-insensitive on any path component;
        # otherwise a one-off prompt injection persists across calls and through
        # the private mirror. Parity with the Claude wiki guard.
        for name in ['CLAUDE.md', 'people/CLAUDE.md', 'claude.md',
                     'CLAUDE.local.md', 'Claude.local.md', '.claude/settings.json',
                     '.mcp.json', 'AGENTS.md', 'agents.md']:
            with self.subTest(name=name), self.assertRaises(bridge.Denied):
                self.policy.write(name, 'SYNTHETIC_INJECTION')
        # No false positives: ordinary pages that merely look similar stay writable.
        for name in ['people/claude-shannon.md', 'claude-notes.md', 'mcp-notes.md']:
            with self.subTest(name=name):
                self.policy.write(name, 'synthetic ordinary page')
                self.assertEqual(self.policy.read(name), 'synthetic ordinary page')
        # The rule is write-only: reading an existing CLAUDE.md is unaffected.
        (self.root / 'CLAUDE.md').write_text('planted before the guard')
        self.assertEqual(self.policy.read('CLAUDE.md'), 'planted before the guard')

    def test_command_matches_tokens_and_never_shell_syntax(self):
        self.assertEqual(self.policy.command_argv('printf "hello world"'),
                         ['printf', 'hello world'])
        self.assertEqual(self.policy.command_argv('git status --short'),
                         ['git', 'status', '--short'])
        for command in ['printf ok; id', 'printf $(id)', 'printf `id`',
                        'printf ok | cat', 'printf ok > output',
                        'printf ok\nid', 'git status-evil', 'env printf ok',
                        'bash -c id', 'printf <(id)']:
            with self.subTest(command=command), self.assertRaises(bridge.Denied):
                self.policy.command_argv(command)

    def test_bridge_refuses_direct_git_push_even_when_profile_allows_git(self):
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
                                'write_roots': [str(self.root)], 'allowed_tools': ['Bash(git *)']})
        self.assertEqual(bridge.git_subcommand(['git', '-C', str(self.root), 'push', 'origin']), 'push')
        with self.assertRaisesRegex(bridge.Denied, 'CCat public-push gate'):
            policy.run_command('git push origin HEAD')

    @requires_sandbox
    def test_allowed_command_executes_and_does_not_evaluate_shell_text(self):
        outcome=self.policy.run_command("printf 'hello; world'")
        self.assertEqual(outcome['exit_code'],0)
        self.assertEqual(outcome['stdout'],'hello; world')
        with self.assertRaises(bridge.Denied):
            self.policy.run_command('printf ok; id')

    @requires_sandbox
    def test_bash_result_survives_mcp_dispatch(self):
        response=bridge.Server(self.policy).dispatch({'method':'tools/call','params':{
            'name':'Bash','arguments':{'command':'printf DISPATCH_OK'}}})
        self.assertFalse(response.get('isError',False))
        result=json.loads(response['content'][0]['text'])
        self.assertEqual(result['exit_code'],0)
        self.assertEqual(result['stdout'],'DISPATCH_OK')

    @requires_sandbox
    def test_command_cannot_read_outside_scope(self):
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Bash(cat *)']})
        outcome=policy.run_command(f'cat {self.outside}')
        self.assertNotEqual(outcome['exit_code'],0)
        self.assertNotIn('SYNTHETIC_PRIVATE',outcome['stdout'])

    @requires_sandbox
    def test_command_cannot_read_credential_files_inside_read_scope(self):
        (self.root/'.env').write_text('SYNTHETIC_SECRET')
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Bash(cat *)']})
        result=policy.run_command('cat .env')
        self.assertNotEqual(result['exit_code'],0)
        self.assertNotIn('SYNTHETIC_SECRET',result['stdout'])

    def test_service_commands_keep_approval_and_file_scope_boundaries(self):
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Bash(augmentagent gmail *)','Bash(aa-gh issue create *)']})
        policy.check_service_argv(['augmentagent','gmail','search','--query','synthetic'])
        policy.check_service_argv(['augmentagent','gmail','compose','--body','synthetic','--post'])
        for argv in [
            ['augmentagent','gmail','send-now','--body','bad'],
            ['augmentagent','gmail','send','synthetic-draft'],
            ['augmentagent','gmail','get-attachment','--out',str(self.outside)],
            ['augmentagent','gmail','get-attachment','--out='+str(self.outside)],
            ['aa-gh','issue','create','--body-file',str(self.outside)],
            ['aa-gh','issue','create','-F'+str(self.outside)],
            ['augmentagent','gmail','compose','--attachment','.env'],
            ['augmentagent','gmail','search','--db',str(self.outside)],
        ]:
            with self.subTest(argv=argv),self.assertRaises(bridge.Denied):
                policy.check_service_argv(argv)

    def test_wiki_attach_is_admitted_only_for_a_wiki_writing_profile(self):
        image=self.root/'owner-image.png'
        image.write_bytes(b'synthetic')
        command=f'augmentagent wiki attach {image} drivers-license'
        wiki=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],
            'allowed_tools':['Read','Write','Edit','Bash(augmentagent wiki attach *)']})
        argv=wiki.command_argv(command)
        self.assertEqual(argv,['augmentagent','wiki','attach',str(image),'drivers-license'])
        wiki.check_service_argv(argv)
        for refused in [
            ['augmentagent','wiki','attach',str(self.outside),'drivers-license'],
            ['augmentagent','wiki','attach','.env','drivers-license'],
            ['augmentagent','wiki','attach'],
            ['augmentagent','wiki','migrate','--to','v2'],
            ['augmentagent','wiki','attach',str(image),'drivers-license','--wiki-dir',str(self.outside.parent)],
        ]:
            with self.subTest(argv=refused),self.assertRaises(bridge.Denied):
                wiki.check_service_argv(refused)
        reader=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Read','Bash(augmentagent gmail *)']})
        with self.assertRaisesRegex(bridge.Denied,'not permitted by this profile'):
            reader.command_argv(command)

    @requires_sandbox
    def test_build_command_uses_disposable_workspace_and_syncs_safe_source_changes(self):
        fakebin=Path(self.temp.name)/'bin';fakebin.mkdir()
        cargo=fakebin/'cargo'
        cargo.write_text("""#!/usr/bin/python3
from pathlib import Path
import os
assert 'SYNTHETIC_TOKEN' not in os.environ
assert not Path('.env').exists()
Path('source.rs').write_text('formatted source\\n')
Path('Cargo.lock').write_text('synthetic lock\\n')
Path('target').mkdir(exist_ok=True)
Path('target/artifact').write_text('generated build output')
print('SYNTHETIC_BUILD_OK')
""")
        cargo.chmod(0o700)
        (self.root/'source.rs').write_text('source')
        (self.root/'.env').write_text('SYNTHETIC_TOKEN=PRIVATE')
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Edit','Bash(cargo *)'],
            'environment':{'PATH':str(fakebin)+':/usr/bin','SYNTHETIC_TOKEN':'PRIVATE'}})
        result=policy.run_command('cargo test')
        self.assertEqual(result['exit_code'],0,result)
        self.assertIn('SYNTHETIC_BUILD_OK',result['stdout'])
        self.assertEqual((self.root/'source.rs').read_text(),'formatted source\n')
        self.assertEqual((self.root/'Cargo.lock').read_text(),'synthetic lock\n')
        self.assertFalse((self.root/'target').exists())
        self.assertEqual((self.root/'.env').read_text(),'SYNTHETIC_TOKEN=PRIVATE')

    @requires_sandbox
    def test_build_preserves_home_identity_without_granting_home_file_access(self):
        fakebin=Path(self.temp.name)/'bin';fakebin.mkdir()
        owner=Path(self.temp.name)/'owner';owner.mkdir()
        (owner/'private.txt').write_text('SYNTHETIC_PRIVATE')
        cargo=fakebin/'cargo'
        cargo.write_text('''#!/usr/bin/python3
import os
from pathlib import Path
assert os.environ.get('HOME'), 'OS home identity was dropped'
try:
    (Path(os.environ['HOME'])/'private.txt').read_text()
except PermissionError:
    print('HOME_CONTENT_DENIED')
else:
    raise AssertionError('home file escaped confinement')
''')
        cargo.chmod(0o700)
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Bash(cargo *)'],
            'environment':{'PATH':str(fakebin)+':/usr/bin','HOME':str(owner)}})
        result=policy.run_command('cargo test')
        self.assertEqual(result['exit_code'],0,result)
        self.assertIn('HOME_CONTENT_DENIED',result['stdout'])

    def test_dependency_copy_preserves_links_as_data_and_rejects_nonregular_roots(self):
        import os
        source = Path(self.temp.name) / 'dependencies'; source.mkdir()
        private = Path(self.temp.name) / 'private.txt'; private.write_text('SYNTHETIC_PRIVATE')
        (source / 'link').symlink_to(private)
        (source / 'index.js').write_text('SYNTHETIC_PACKAGE')
        target = Path(self.temp.name) / 'copy'
        bridge.copy_dependency_tree(source, target)
        self.assertTrue((target / 'link').is_symlink())
        self.assertEqual(os.readlink(target / 'link'), str(private))
        self.assertEqual((target / 'index.js').read_text(), 'SYNTHETIC_PACKAGE')
        self.assertEqual(private.read_text(), 'SYNTHETIC_PRIVATE')
        root_link = Path(self.temp.name) / 'root-link'; root_link.symlink_to(source)
        with self.assertRaises(bridge.Denied):
            bridge.copy_dependency_tree(root_link, Path(self.temp.name) / 'invalid')
        os.mkfifo(source / 'fifo')
        with self.assertRaises((bridge.Denied, OSError)):
            bridge.copy_dependency_tree(source, Path(self.temp.name) / 'fifo-copy')

    @requires_sandbox
    def test_real_cargo_can_build_and_test_a_dependency_free_fixture(self):
        import shutil
        if not shutil.which('cargo'):
            self.skipTest('Cargo is not installed')
        (self.root/'src').mkdir()
        (self.root/'Cargo.toml').write_text('[package]\nname="synthetic-build"\nversion="0.1.0"\nedition="2021"\n')
        (self.root/'src/lib.rs').write_text('#[test] fn synthetic_passes() { assert_eq!(2 + 2, 4); }\n')
        import os
        # The harness gives this test an isolated HOME. Supply only the
        # operator's already-provisioned Rust caches to this trusted fixture;
        # production Policy must not inherit these ambient settings implicitly.
        runtime = {key: os.environ.get(key, str(Path.home() / fallback))
                   for key, fallback in [('CARGO_HOME', '.cargo'), ('RUSTUP_HOME', '.rustup')]}
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Edit','Bash(cargo *)'],
            'environment': runtime})
        outcome=policy.run_command('cargo test --offline',timeout=60)
        self.assertEqual(outcome['exit_code'],0,outcome)
        self.assertIn('1 passed',outcome['stdout'])
        self.assertFalse((self.root/'target').exists())

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG') and
                         __import__('os').environ.get('JARVIS_TEST_PACKAGE_NETWORK'),
                         'requires a private sandbox runtime and explicit public crate GET probe')
    def test_vm_builds_uncached_public_crate_and_reuses_it_offline(self):
        import os
        private = Path(self.temp.name)
        registry = private / 'empty-registry'; registry.mkdir()
        config = json.loads(Path(os.environ['JARVIS_TEST_SANDBOX_CONFIG']).read_text())
        config['registry'] = str(registry)
        config_file = private / 'runtime.json'; config_file.write_text(json.dumps(config)); config_file.chmod(0o600)
        (self.root / 'src').mkdir()
        (self.root / 'Cargo.toml').write_text('[package]\nname="synthetic-registry-probe"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nitoa="=1.0.15"\n')
        (self.root / 'src/lib.rs').write_text('#[test] fn formats_fixture() { assert_eq!(itoa::Buffer::new().format(42), "42"); }\n')
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Bash(cargo *)'],
            'build_vm_config': str(config_file), 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        self.addCleanup(policy.close)
        first = policy.run_command('cargo test', timeout=90)
        self.assertEqual(first['exit_code'], 0, first)
        self.assertIn('1 passed', first['stdout'])
        second = policy.run_command('cargo test --offline', timeout=90)
        self.assertEqual(second['exit_code'], 0, second)
        self.assertEqual(list(registry.iterdir()), [], 'operator cache must stay read-only')
        self.assertIn('registry+https://github.com/rust-lang/crates.io-index', (self.root / 'Cargo.lock').read_text())
        self.assertNotIn('127.0.0.1', (self.root / 'Cargo.lock').read_text())
        self.assertFalse((self.root / 'target').exists())
        self.assertFalse((self.root / '.cargo-home').exists(), 'private caches must not be reconciled into source')

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG') and
                         __import__('os').environ.get('JARVIS_TEST_PACKAGE_NETWORK'),
                         'requires a private sandbox runtime and explicit public package GET probe')
    def test_vm_installs_uncached_public_npm_package_without_general_network(self):
        import os
        (self.root / 'package.json').write_text(json.dumps({'name': 'synthetic-registry-probe',
            'version': '1.0.0', 'scripts': {'test': 'node probe.js'}}))
        (self.root / 'probe.js').write_text("""const assert=require('assert'),fs=require('fs'),net=require('net'),https=require('https');
assert.equal(require('is-number')(42),true); assert.equal(require('is-number')('abc'),false);
assert.deepEqual(fs.readdirSync('/sys/class/net'),['lo']);
assert.throws(()=>fs.readFileSync('/root/registry-key.pem'),error=>error.code==='EACCES');
const direct=new Promise((resolve,reject)=>{
 const socket=net.connect({host:'1.1.1.1',port:80}); socket.once('connect',()=>reject(new Error('general network escaped')));
 socket.once('error',()=>resolve());
});
function denied(options,expected) { return new Promise((resolve,reject)=>{
 const request=https.request('https://registry.npmjs.org/is-number',options,response=>{
  try { assert.equal(response.statusCode,expected); response.resume(); response.once('end',resolve); }
  catch(error) { reject(error); }
 }); request.once('error',reject); request.end();
}); }
Promise.all([direct,denied({method:'POST'},405),denied({servername:'registry.npmjs.org',headers:{Host:'example.invalid'}},403)])
 .then(()=>console.log('SYNTHETIC_PUBLIC_PACKAGE_OK_NETWORK_BLOCKED')).catch(error=>{console.error(error);process.exitCode=1;});""")
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Bash(npm *)'],
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'], 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        self.addCleanup(policy.close)
        installed = policy.run_command('npm install is-number@7.0.0 --no-audit --no-fund --fetch-retries=0 --fetch-timeout=10000', timeout=60)
        self.assertEqual(installed['exit_code'], 0, installed)
        self.assertEqual(json.loads((self.root / 'package.json').read_text())['dependencies']['is-number'], '^7.0.0')
        self.assertIn('https://registry.npmjs.org/is-number/', (self.root / 'package-lock.json').read_text())
        self.assertNotIn('127.0.0.1', (self.root / 'package-lock.json').read_text())
        built = policy.run_command('npm test --offline', timeout=60)
        self.assertEqual(built['exit_code'], 0, built)
        self.assertIn('SYNTHETIC_PUBLIC_PACKAGE_OK_NETWORK_BLOCKED', built['stdout'])
        self.assertFalse((self.root / 'node_modules').exists())
        fresh = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Bash(npm *)'],
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'], 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        self.addCleanup(fresh.close)
        restored = fresh.run_command('npm ci --no-audit --no-fund --fetch-retries=0 --fetch-timeout=10000', timeout=60)
        self.assertEqual(restored['exit_code'], 0, restored)


    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG'), 'requires a private sandbox runtime')
    def test_vm_npm_ci_installs_local_locked_dependency_and_next_build_uses_it(self):
        import io
        import os
        import tarfile
        with tarfile.open(self.root / 'fixture.tgz', 'w:gz') as archive:
            for name, data in {
                'package/package.json': json.dumps({'name': 'fixture', 'version': '1.0.0',
                    'scripts': {'install': 'node-gyp rebuild && node install.js'}}),
                'package/index.js': "if(require('./build/Release/fixture.node').answer!==42) throw new Error('native fixture failed'); module.exports='SYNTHETIC_INSTALLED';",
                'package/install.js': "require('fs').writeFileSync('installed.txt','SYNTHETIC_GUEST_INSTALL');",
                'package/binding.gyp': json.dumps({'targets': [{'target_name': 'fixture', 'sources': ['fixture.cc']}]}),
                'package/fixture.cc': '#include <node_api.h>\nnapi_value Init(napi_env env, napi_value exports) { napi_value answer; napi_create_int32(env,42,&answer); napi_set_named_property(env,exports,"answer",answer); return exports; }\nNAPI_MODULE(NODE_GYP_MODULE_NAME, Init)\n',
            }.items():
                raw = data.encode(); info = tarfile.TarInfo(name); info.size = len(raw)
                archive.addfile(info, io.BytesIO(raw))
        (self.root / 'package.json').write_text(json.dumps({'name': 'synthetic-install', 'version': '1.0.0',
            'dependencies': {'fixture': 'file:fixture.tgz'}, 'scripts': {'test': 'node test.js'}}))
        (self.root / 'test.js').write_text("""const fs=require('fs');
if(require('fixture')!=='SYNTHETIC_INSTALLED') throw new Error('old dependency');
if(fs.readFileSync('node_modules/fixture/installed.txt','utf8')!=='SYNTHETIC_GUEST_INSTALL') throw new Error('install script missing');
try { fs.writeFileSync('node_modules/fixture/installed.txt','MUST_NOT_WRITE'); throw new Error('writable cache'); }
catch(error) { if(error.code!=='EROFS') throw error; }
console.log('SYNTHETIC_INSTALL_BUILD_OK');""")
        # Generate the local-file lock without lifecycle scripts or network.
        locked = subprocess.run(['npm', 'install', '--package-lock-only', '--ignore-scripts', '--offline',
            '--no-audit', '--no-fund'], cwd=self.root, capture_output=True, text=True,
            env={'PATH': os.defpath, 'HOME': self.temp.name, 'NPM_CONFIG_USERCONFIG': '/dev/null',
                 'NPM_CONFIG_GLOBALCONFIG': str(Path(self.temp.name) / 'empty-global-config')}, timeout=30)
        self.assertEqual(locked.returncode, 0, locked.stderr)
        old = self.root / 'node_modules/fixture'; old.mkdir(parents=True)
        (old / 'index.js').write_text("module.exports='SYNTHETIC_OLD';")
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Edit', 'Bash(npm *)'],
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'], 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        installed = policy.run_command('npm ci --offline --no-audit --no-fund', timeout=60)
        self.assertEqual(installed['exit_code'], 0, installed)
        built = policy.run_command('npm test --offline', timeout=60)
        self.assertEqual(built['exit_code'], 0, built)
        self.assertIn('SYNTHETIC_INSTALL_BUILD_OK', built['stdout'])
        self.assertEqual((old / 'index.js').read_text(), "module.exports='SYNTHETIC_OLD';")
        self.assertFalse((old / 'installed.txt').exists(), 'guest install must not mutate host dependencies')
        owned_cache = Path(policy._node_install_cache[2].name)
        self.assertTrue(owned_cache.exists())
        changed = json.loads((self.root / 'package.json').read_text())
        changed['dependencies']['fixture'] = 'file:different-fixture.tgz'
        (self.root / 'package.json').write_text(json.dumps(changed))
        stale = policy.run_command('npm test --offline', timeout=60)
        self.assertNotEqual(stale['exit_code'], 0, 'changed resolution must not reuse this bridge install')
        bridge.Server(policy).close()
        self.assertFalse(owned_cache.exists(), 'closing the bridge must remove its private dependency copy')


    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG'), 'requires a private sandbox runtime')
    def test_vm_install_rejects_concurrent_manifest_edit_before_sync(self):
        import os
        from unittest.mock import patch
        (self.root / 'package.json').write_text(json.dumps({'name': 'synthetic-race', 'version': '1.0.0'}))
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Bash(npm *)'],
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'], 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        original_copy = bridge.BuildSnapshot.__init__
        def concurrent_owner_edit(snapshot, *args, **kwargs):
            original_copy(snapshot, *args, **kwargs)
            (self.root / 'package.json').write_text(json.dumps({'name': 'synthetic-owner-edit', 'version': '2.0.0'}))
        with patch.object(bridge.BuildSnapshot, '__init__', concurrent_owner_edit):
            with self.assertRaisesRegex(bridge.Denied, 'manifests changed'):
                policy.run_command('npm install --offline --no-audit --no-fund', timeout=60)
        self.assertEqual(json.loads((self.root / 'package.json').read_text())['name'], 'synthetic-owner-edit')
        self.assertFalse((self.root / 'package-lock.json').exists(), 'stale lock must not reach the checkout before rejection')
        self.assertIsNone(policy._node_install_cache)

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG'), 'requires a private VM runtime')
    def test_vm_build_dispatch_supports_loopback_dependencies_and_guarded_reconciliation(self):
        import os
        (self.root / 'node_modules/fixture').mkdir(parents=True)
        (self.root / 'node_modules/fixture/index.js').write_text("module.exports='SYNTHETIC_DEPENDENCY';")
        self.policy.write('source.txt', 'before')
        self.policy.write('obsolete.txt', 'remove this source')
        self.policy.write('package.json', json.dumps({'scripts': {'test': 'node job.js'}}))
        self.policy.write('job.js', """const net=require('node:net'),fs=require('node:fs');
const child=require('node:child_process').spawnSync('setsid',['true']);
if(child.status!==0) throw new Error('session failed');
const server=net.createServer(); server.listen(0,'127.0.0.1',()=>{
 console.log(require('fixture')); fs.writeFileSync('source.txt','after');
 fs.writeFileSync('asset.bin',Buffer.from([0,255,7]));
 if(fs.existsSync('obsolete.txt')) fs.unlinkSync('obsolete.txt');server.close();
});""")
        config = {'cwd': str(self.root), 'read_roots': [str(self.root)], 'write_roots': [str(self.root)],
            'allowed_tools': ['Read', 'Write', 'Bash(npm *)'],
            'environment': {'PATH': '/nonexistent-synthetic-host-bin'},
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'], 'build_scratch_dir': os.environ.get('JARVIS_TEST_BUILD_SCRATCH')}
        outcome = bridge.Policy(config).run_command(f'npm --prefix={self.root} test --offline', timeout=30)
        self.assertEqual(outcome['exit_code'], 0, outcome)
        self.assertIn('SYNTHETIC_DEPENDENCY', outcome['stdout'])
        self.assertEqual(self.policy.read('source.txt'), 'after')
        self.assertEqual((self.root/'asset.bin').read_bytes(),b'\x00\xff\x07')
        self.assertFalse((self.root/'obsolete.txt').exists())
        self.policy.write('source.txt', 'before')
        hook = Path(self.temp.name) / 'deny-write.py'
        hook.write_text("print('{\"decision\":\"block\"}')")
        config['settings'] = {'hooks': {'PreToolUse': [{'matcher': 'Write',
            'hooks': [{'type': 'command', 'command': f'{sys.executable} {hook}'}]}]}}
        with self.assertRaises(bridge.Denied):
            bridge.Policy(config).run_command('npm test --offline', timeout=30)
        self.assertEqual(self.policy.read('source.txt'), 'before')

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG'), 'requires a private sandbox runtime')
    def test_vm_npm_workspace_dependencies_are_available_and_readonly(self):
        import os
        package=self.root/'packages/worker space'
        (package/'node_modules/fixture').mkdir(parents=True)
        dependency=package/'node_modules/fixture/index.js'
        dependency.write_text("module.exports='SYNTHETIC_NESTED_DEPENDENCY';")
        (package/'package.json').write_text(json.dumps({'scripts':{'test':'node job.js'}}))
        (package/'job.js').write_text("""const fs=require('node:fs');
console.log(require('fixture'));
let denied=false;
try { fs.writeFileSync('node_modules/fixture/index.js','UNAUTHORIZED'); }
catch(error) { denied=true; }
if(!denied) throw new Error('dependency mount was writable');
fs.writeFileSync('result.txt','SYNTHETIC_WORKSPACE_OK');
""")
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Bash(npm *)'],
            'build_vm_config':os.environ['JARVIS_TEST_SANDBOX_CONFIG'],'build_scratch_dir':os.environ.get('JARVIS_TEST_BUILD_SCRATCH')})
        outcome=policy.run_command("npm --prefix 'packages/worker space' test --offline",timeout=30)
        self.assertEqual(outcome['exit_code'],0,outcome)
        self.assertIn('SYNTHETIC_NESTED_DEPENDENCY',outcome['stdout'])
        self.assertEqual((package/'result.txt').read_text(),'SYNTHETIC_WORKSPACE_OK')
        self.assertEqual(dependency.read_text(),"module.exports='SYNTHETIC_NESTED_DEPENDENCY';")

    def linked_dependency_fixture(self):
        main=Path(self.temp.name)/'main'
        main.mkdir()
        def git(*args):
            subprocess.run(['git',*args],cwd=main,check=True,capture_output=True)
        git('init','--initial-branch=main')
        package={'name':'synthetic','version':'1.0.0','dependencies':{'fixture':'1.0.0'},
            'scripts':{'test':'node job.js'}}
        (main/'package.json').write_text(json.dumps(package))
        (main/'package-lock.json').write_text(json.dumps({'lockfileVersion':3,'packages':{'':package}}))
        (main/'job.js').write_text("console.log(require('fixture'));")
        git('add','.')
        git('-c','user.name=Synthetic','-c','user.email=fixture@example.com','commit','-qm','fixture')
        linked=Path(self.temp.name)/'linked'
        git('worktree','add','-b','synthetic-build',str(linked))
        (main/'node_modules/fixture').mkdir(parents=True)
        (main/'node_modules/fixture/index.js').write_text("module.exports='SYNTHETIC_DEPENDENCY';")
        policy=bridge.Policy({'cwd':str(linked),'read_roots':[str(linked)],
            'write_roots':[str(linked)],'allowed_tools':['Read','Write','Bash(npm *)']})
        return main,linked,policy

    def test_linked_worktree_reuses_dependencies_only_with_matching_resolution(self):
        main,linked,policy=self.linked_dependency_fixture()
        self.assertEqual(policy.node_dependency_roots(), [('node_modules',main/'node_modules')])
        # Changing project code or test scripts does not change dependency resolution.
        package=json.loads((linked/'package.json').read_text())
        package['scripts']['test']='node changed-test.js'
        (linked/'package.json').write_text(json.dumps(package))
        self.assertEqual(policy.node_dependency_roots(), [('node_modules',main/'node_modules')])
        package['dependencies']['fixture']='2.0.0'
        (linked/'package.json').write_text(json.dumps(package))
        with self.assertRaisesRegex(bridge.Denied,'dependency'):
            policy.node_dependency_roots()

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG'), 'requires a private sandbox runtime')
    def test_vm_build_in_fresh_worktree_uses_readonly_checkout_dependencies(self):
        import os
        main,linked,policy=self.linked_dependency_fixture()
        policy.build_vm_config=os.environ['JARVIS_TEST_SANDBOX_CONFIG'];policy.build_runner='vm'
        policy._scratch=bridge.BuildScratch(os.environ.get('JARVIS_TEST_BUILD_SCRATCH'))
        (linked/'job.js').write_text("""const fs=require('node:fs');
if(require('fixture')!=='SYNTHETIC_DEPENDENCY') throw new Error('missing dependency');
let denied=false;
try {fs.writeFileSync('node_modules/fixture/index.js','UNAUTHORIZED');} catch(error) {denied=true;}
if(!denied) throw new Error('writable dependency');
fs.writeFileSync('result.txt','SYNTHETIC_LINKED_BUILD_OK');
""")
        result=policy.run_command('npm test --offline',timeout=30)
        self.assertEqual(result['exit_code'],0,result)
        self.assertEqual((linked/'result.txt').read_text(),'SYNTHETIC_LINKED_BUILD_OK')
        self.assertFalse((linked/'node_modules').exists())
        self.assertEqual((main/'node_modules/fixture/index.js').read_text(),"module.exports='SYNTHETIC_DEPENDENCY';")
        with self.assertRaises(bridge.Denied): policy.read(str(main/'package.json'))

    def test_linked_dependencies_ignore_unrelated_or_unlocked_installs(self):
        main,linked,policy=self.linked_dependency_fixture()
        (main/'unrelated/node_modules').mkdir(parents=True)
        (main/'unrelated/package.json').write_text('{}')
        (main/'unrelated/package-lock.json').write_text('{}')
        for root in (main,linked):
            (root/'sidecar').mkdir()
            (root/'sidecar/package.json').write_text('{"dependencies":{"fixture":"1.0.0"}}')
        (main/'sidecar/node_modules').mkdir()
        (main/'sidecar/package-lock.json').write_text('{}')
        self.assertEqual(policy.node_dependency_roots(), [('node_modules',main/'node_modules')])

    def test_linked_worktree_rejects_changed_lock_and_symlinked_manifest(self):
        main,linked,policy=self.linked_dependency_fixture()
        lock=linked/'package-lock.json'
        original=lock.read_bytes()
        lock.write_text('{}')
        with self.assertRaises(bridge.Denied): policy.node_dependency_roots()
        lock.write_bytes(original)
        manifest=linked/'package.json'
        manifest.unlink();manifest.symlink_to(main/'package.json')
        with self.assertRaises(bridge.Denied): policy.node_dependency_roots()

    def test_dependency_discovery_rejects_links_and_excludes_control_and_build_paths(self):
        for relative in ['node_modules','packages/widget/node_modules','.git/node_modules','target/node_modules']:
            (self.root/relative).mkdir(parents=True)
        found=self.policy.node_dependency_roots()
        self.assertEqual({relative for relative,_ in found},{'node_modules','packages/widget/node_modules'})
        nested=self.root/'packages/widget/node_modules'
        nested.rmdir();nested.symlink_to(self.root/'node_modules')
        with self.assertRaises(bridge.Denied): self.policy.node_dependency_roots()

    def test_build_reconciles_binary_sources_and_deletions(self):
        (self.root/'asset.bin').write_bytes(b'\x00\xffold')
        (self.root/'obsolete.rs').write_text('obsolete')
        snapshot=bridge.BuildSnapshot(self.policy,Path(self.temp.name)/'snapshot')
        (snapshot.root/'asset.bin').write_bytes(b'\x00\xffnew')
        (snapshot.root/'new.bin').write_bytes(b'\x00\xffcreated')
        (snapshot.root/'obsolete.rs').unlink()
        (snapshot.root/'target').mkdir()
        (snapshot.root/'target/output.bin').write_bytes(b'\xffexcluded')
        snapshot.sync()
        self.assertEqual((self.root/'asset.bin').read_bytes(),b'\x00\xffnew')
        self.assertEqual((self.root/'new.bin').read_bytes(),b'\x00\xffcreated')
        self.assertFalse((self.root/'obsolete.rs').exists())
        self.assertFalse((self.root/'target').exists())

    def test_build_deletion_refuses_concurrent_edits_and_symlink_substitution(self):
        (self.root/'source.rs').write_text('original')
        snapshot=bridge.BuildSnapshot(self.policy,Path(self.temp.name)/'snapshot')
        (snapshot.root/'source.rs').unlink()
        (self.root/'source.rs').write_text('concurrent')
        with self.assertRaises(bridge.Denied): snapshot.sync()
        self.assertEqual((self.root/'source.rs').read_text(),'concurrent')
        (self.root/'source.rs').write_text('original')
        (snapshot.root/'source.rs').symlink_to(self.outside)
        with self.assertRaises(bridge.Denied): snapshot.sync()
        self.assertEqual((self.root/'source.rs').read_text(),'original')

    def test_binary_reconciliation_does_not_skip_text_hook_contracts(self):
        import re
        snapshot=bridge.BuildSnapshot(self.policy,Path(self.temp.name)/'snapshot')
        (snapshot.root/'asset.bin').write_bytes(b'\xffnew')
        self.policy.hooks=[(re.compile('Write'),['true'])]
        with self.assertRaisesRegex(bridge.Denied,'hook'):
            snapshot.sync()
        self.assertFalse((self.root/'asset.bin').exists())

    def test_build_reconciliation_preserves_concurrent_source_edits(self):
        (self.root/'source.rs').write_text('original')
        snapshot=bridge.BuildSnapshot(self.policy,Path(self.temp.name)/'snapshot')
        (snapshot.root/'source.rs').write_text('formatter output')
        (self.root/'source.rs').write_text('concurrent editor output')
        with self.assertRaisesRegex(bridge.Denied,'source changed during build'):
            snapshot.sync()
        self.assertEqual((self.root/'source.rs').read_text(),'concurrent editor output')

    @requires_sandbox
    def test_build_background_child_is_stopped_when_parent_exits(self):
        import os
        import time
        fakebin=Path(self.temp.name)/'bin';fakebin.mkdir()
        cargo=fakebin/'cargo'
        cargo.write_text('''#!/usr/bin/python3
import subprocess
child=subprocess.Popen(['/usr/bin/python3','-c','import time; time.sleep(30)'])
print(child.pid, flush=True)
''')
        cargo.chmod(0o700)
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Bash(cargo *)'],
            'environment':{'PATH':str(fakebin)+':/usr/bin'}})
        outcome=policy.run_command('cargo test')
        self.assertEqual(outcome['exit_code'],0,outcome)
        pid=int(outcome['stdout'].strip())
        deadline=time.monotonic()+2
        while time.monotonic()<deadline:
            try:
                state=Path(f'/proc/{pid}/stat').read_text().split(') ',1)[1].split()[0]
            except (FileNotFoundError, ProcessLookupError):  # exited before or during the read
                return
            if state=='Z':
                return
            time.sleep(0.01)
        self.fail('command descendant survived process-group cleanup')

    def test_build_reconciliation_does_not_follow_created_symlinks(self):
        snapshot=bridge.BuildSnapshot(self.policy,Path(self.temp.name)/'snapshot')
        (snapshot.root/'escape.txt').symlink_to(self.outside)
        snapshot.sync()
        self.assertFalse((self.root/'escape.txt').exists())

    @requires_sandbox
    def test_git_diff_reads_worktree_metadata_without_writing_it(self):
        subprocess.run(['git','init','-q',str(self.root)],check=True)
        (self.root/'tracked.txt').write_text('before\n')
        subprocess.run(['git','-C',str(self.root),'add','tracked.txt'],check=True)
        subprocess.run(['git','-C',str(self.root),'-c','user.name=Synthetic Tester',
                        '-c','user.email=tester@example.com','commit','-qm','fixture'],check=True)
        (self.root/'tracked.txt').write_text('after\n')
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Bash(git diff*)','Bash(git status*)']})
        result=policy.run_command('git diff -- tracked.txt')
        self.assertEqual(result['exit_code'],0,result)
        self.assertIn('+after',result['stdout'])
        with self.assertRaises(bridge.Denied):
            policy.run_command('git diff --ext-diff')

    @requires_sandbox
    def test_git_metadata_grant_cannot_be_used_as_unscoped_file_reader(self):
        subprocess.run(['git','init','-q',str(self.root)],check=True)
        protected=self.root/'.git'/'synthetic-private-metadata'
        protected.write_text('SYNTHETIC_METADATA_ONLY')
        (self.root/'innocent.txt').symlink_to(protected)
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Read','Bash(git diff*)']})
        with self.assertRaises(bridge.Denied):
            policy.read(str(protected))
        for command in [
            'git diff --no-index .git/synthetic-private-metadata /dev/null',
            f'git diff --no-index {protected} /dev/null',
            'git diff .git/synthetic-private-metadata /dev/null',
            'git diff -- .git/synthetic-private-metadata /dev/null',
            'git diff innocent.txt /dev/null',
            f'git --git-dir={self.root / ".git"} diff --no-index .git/synthetic-private-metadata /dev/null',
            f'git -C {self.root} diff --no-index .git/synthetic-private-metadata /dev/null',
            'git show HEAD:.env',
            'git difftool --extcmd=cat',
        ]:
            with self.assertRaises(bridge.Denied):
                policy.run_command(command)
        self.assertEqual(protected.read_text(),'SYNTHETIC_METADATA_ONLY')

    @requires_sandbox
    def test_explicit_git_object_readers_reject_protected_blob_names(self):
        subprocess.run(['git','init','-q',str(self.root)],check=True)
        (self.root/'source.txt').write_text('public fixture\n')
        (self.root/'.env').write_text('SYNTHETIC_SECRET\n')
        (self.root/'.ssh').mkdir()
        (self.root/'.ssh/config').write_text('SYNTHETIC_CONTROL\n')
        subprocess.run(['git','-C',str(self.root),'add','.'],check=True)
        subprocess.run(['git','-C',str(self.root),'-c','user.name=Synthetic Tester',
                        '-c','user.email=tester@example.com','commit','-qm','fixture'],check=True)
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Bash(git show*)','Bash(git cat-file*)']})
        for command in ['git show HEAD:.env','git cat-file -p HEAD:.ssh/config',
                        'git show HEAD:sub/.env.local','git show :0:.env']:
            with self.assertRaises(bridge.Denied):policy.run_command(command)
        result=policy.run_command('git show HEAD:source.txt')
        self.assertEqual(result['exit_code'],0,result)
        self.assertIn('public fixture',result['stdout'])

    @requires_sandbox
    def test_git_object_reads_do_not_disclose_protected_source_history(self):
        subprocess.run(['git','init','-q',str(self.root)],check=True)
        (self.root/'source.txt').write_text('before\n')
        (self.root/'.env').write_text('SYNTHETIC_OLD_SECRET\n')
        subprocess.run(['git','-C',str(self.root),'add','.'],check=True)
        subprocess.run(['git','-C',str(self.root),'-c','user.name=Synthetic Tester',
                        '-c','user.email=tester@example.com','commit','-qm','fixture'],check=True)
        (self.root/'source.txt').write_text('after\n')
        (self.root/'.env').write_text('SYNTHETIC_NEW_SECRET\n')
        policy=bridge.Policy({'cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[],'allowed_tools':['Bash(git diff*)','Bash(git log*)']})
        result=policy.run_command('git diff')
        self.assertEqual(result['exit_code'],0,result)
        self.assertIn('+after',result['stdout'])
        self.assertNotIn('SYNTHETIC_',result['stdout'])
        history=policy.run_command('git log -p')
        self.assertEqual(history['exit_code'],0,history)
        self.assertNotIn('SYNTHETIC_OLD_SECRET',history['stdout'])
        with self.assertRaises(bridge.Denied):
            policy.run_command('git diff HEAD:.env HEAD:source.txt')

    @requires_sandbox
    def test_real_npm_can_run_a_dependency_free_project_test(self):
        import shutil
        if not shutil.which('npm'):
            self.skipTest('npm is not installed')
        (self.root/'package.json').write_text(json.dumps({'name':'synthetic-build','version':'1.0.0',
            'scripts':{'test':"node -e \"require('node:assert').equal(2+2,4); console.log('NPM_FIXTURE_OK')\""}}))
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Edit','Bash(npm *)']})
        outcome=policy.run_command('npm test --offline',timeout=60)
        self.assertEqual(outcome['exit_code'],0,outcome)
        self.assertIn('NPM_FIXTURE_OK',outcome['stdout'])
        self.assertFalse((self.root/'.npm-cache').exists())

    @requires_sandbox
    def test_npm_uses_existing_dependencies_without_allowing_changes(self):
        import shutil
        if not shutil.which('npm'):
            self.skipTest('npm is not installed')
        module=self.root/'node_modules/synthetic-dependency'
        module.mkdir(parents=True)
        (module/'index.js').write_text('module.exports = 42;\n')
        (self.root/'test.js').write_text('''const assert = require('node:assert');
const fs = require('node:fs');
assert.equal(require('synthetic-dependency'), 42);
assert.throws(() => fs.writeFileSync(require.resolve('synthetic-dependency'), 'bad'),
              error => error.code === 'EACCES' || error.code === 'EPERM');
console.log('DEPENDENCY_FIXTURE_OK');
''')
        (self.root/'package.json').write_text(json.dumps({'name':'synthetic-build','version':'1.0.0',
            'scripts':{'test':'node test.js'}}))
        policy=bridge.Policy({'build_runner':'host','cwd':str(self.root),'read_roots':[str(self.root)],
            'write_roots':[str(self.root)],'allowed_tools':['Read','Write','Edit','Bash(npm *)']})
        outcome=policy.run_command('npm test --offline',timeout=60)
        self.assertEqual(outcome['exit_code'],0,outcome)
        self.assertIn('DEPENDENCY_FIXTURE_OK',outcome['stdout'])
        self.assertEqual((module/'index.js').read_text(),'module.exports = 42;\n')

    def test_literal_shell_characters_in_argument_are_data(self):
        self.assertEqual(self.policy.command_argv("printf 'hello; world'"),
                         ['printf', 'hello; world'])

    def test_unknown_tool_or_malformed_policy_fails_closed(self):
        with self.assertRaises(bridge.Denied):
            bridge.Policy({'cwd': str(self.root), 'allowed_tools': ['FutureTool']})
        with self.assertRaises(bridge.Denied):
            bridge.Policy({'cwd': '/', 'read_roots': ['/'], 'allowed_tools': ['Read']})

    def test_edit_requires_unique_match(self):
        self.policy.write('note.md', 'same same')
        with self.assertRaises(bridge.Denied):
            self.policy.edit('note.md', 'same', 'changed')
        self.assertEqual(self.policy.read('note.md'), 'same same')


class HandoffTests(unittest.TestCase):
    def test_composio_status_remains_live_but_start_and_complete_are_mutations(self):
        args = {'attempt_id': 'synthetic-attempt'}
        self.assertTrue(bridge.read_only_operation('mcp__composio_auth__auth_status', args))
        for name in ('start_auth', 'complete_auth', 'unknown'):
            self.assertFalse(bridge.read_only_operation('mcp__composio_auth__' + name, args))
        self.assertFalse(bridge.read_only_operation('mcp__composio_auth__auth_status', {**args, 'extra': True}))
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            for identifier in ('poll-1', 'poll-2'):
                event = {'tool_name': 'mcp__composio_auth__auth_status', 'tool_input': args, 'tool_use_id': identifier}
                journal.observe_hook({**event, 'hook_event_name': 'PreToolUse'})
                journal.observe_hook({**event, 'hook_event_name': 'PostToolUse', 'tool_response': 'INITIATED'})
            self.assertEqual(journal.inspect(), [])

    def test_computer_status_polls_remain_live_while_mutations_keep_replay_protection(self):
        name = 'mcp__computer__computer_task'
        arguments = {'operation': 'status', 'taskId': 'synthetic-task'}
        self.assertTrue(bridge.read_only_operation(name, arguments))
        for operation in ('start', 'cancel', 'resume', 'unknown'):
            self.assertFalse(bridge.read_only_operation(name, {'operation': operation, 'taskId': 'synthetic-task'}))
        self.assertFalse(bridge.read_only_operation(name, {**arguments, 'goal': 'mutating payload'}))
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            for identifier in ('poll-1', 'poll-2'):
                event = {'tool_name': name, 'tool_input': arguments, 'tool_use_id': identifier}
                journal.observe_hook({**event, 'hook_event_name': 'PreToolUse'})
                journal.observe_hook({**event, 'hook_event_name': 'PostToolUse', 'tool_response': 'running'})
            self.assertEqual(journal.inspect(), [])

    # #2519: TabAgent browser tools. Pure page reads must stay live (a re-read
    # after the page changes is a new observation, not a replayed effect), and
    # UI actions legitimately repeat with identical arguments.
    TABAGENT_READS = {
        'page_snapshot': {'mode': 'interactive', 'maxTokens': 3000},
        'page_markdown': {'maxChars': 2500},
        'page_text': {},
        'page_find': {'by': 'role', 'value': 'textbox'},
        'extract_table': {'index': 0, 'format': 'json'},
        'extract_links': {'filter': '/in/', 'limit': 20},
        'nav_wait': {'for': 'text', 'value': 'Add a comment'},
    }

    @staticmethod
    def primary_call(journal, name, arguments, identifier, response='synthetic-ok'):
        event = {'tool_name': name, 'tool_input': arguments, 'tool_use_id': identifier}
        journal.observe_hook({**event, 'hook_event_name': 'PreToolUse'})
        journal.observe_hook({**event, 'hook_event_name': 'PostToolUse', 'tool_response': response})

    def test_tabagent_reads_remain_live_and_unjournaled(self):
        for leaf, arguments in self.TABAGENT_READS.items():
            with self.subTest(tool=leaf):
                self.assertTrue(bridge.read_only_operation('mcp__tabagent__' + leaf, arguments))
        # nav_wait for=fn runs page JavaScript; it is never a read.
        self.assertFalse(bridge.read_only_operation('mcp__tabagent__nav_wait', {'for': 'fn', 'value': 'x'}))
        self.assertFalse(bridge.read_only_operation('mcp__tabagent__nav_wait', {'value': 'x'}))
        for leaf in ('nav_goto', 'act_click', 'act_type', 'act_press', 'act_select', 'act_check',
                     'act_hover', 'act_scroll', 'act_fill', 'form_fill', 'form_submit', 'dialog_handle',
                     'unknown_tool'):
            with self.subTest(tool=leaf):
                self.assertFalse(bridge.read_only_operation('mcp__tabagent__' + leaf, {'ref': 'e1'}))
        # Names are exact, not a prefix or another server's tool.
        self.assertFalse(bridge.read_only_operation('mcp__tabagent__page_find_and_click', {}))
        self.assertFalse(bridge.read_only_operation('mcp__other__page_find', {}))
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            for leaf, arguments in self.TABAGENT_READS.items():
                for identifier in ('read-1', 'read-2'):
                    self.primary_call(journal, 'mcp__tabagent__' + leaf, arguments, leaf + identifier)
            self.assertEqual(journal.inspect(), [])

    def test_tabagent_tab_list_is_live_while_tab_changes_are_journaled(self):
        name = 'mcp__tabagent__tabs'
        self.assertTrue(bridge.read_only_operation(name, {'action': 'list'}))
        for action in ('new', 'select', 'close', 'unknown'):
            self.assertFalse(bridge.read_only_operation(name, {'action': action}))
        self.assertFalse(bridge.read_only_operation(name, {'action': 'list', 'url': 'https://example.test/'}))
        self.assertFalse(bridge.read_only_operation(name, {}))
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            self.primary_call(journal, name, {'action': 'list'}, 'list-1')
            self.primary_call(journal, name, {'action': 'new', 'url': 'https://example.test/'}, 'new-1')
            self.primary_call(journal, name, {'action': 'list'}, 'list-2')
            self.primary_call(journal, name, {'action': 'close', 'tabId': 7}, 'close-1')
            self.assertEqual([(row['tool'], row['status']) for row in journal.inspect()],
                             [(name, 'completed'), (name, 'completed')])

    def test_tabagent_repeated_identical_click_is_allowed_and_journaled(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            for identifier in ('click-1', 'click-2', 'click-3'):
                self.primary_call(journal, 'mcp__tabagent__act_click', {'ref': 'e45'}, identifier)
            for leaf, arguments in (('act_scroll', {'dy': 1600}), ('act_press', {'key': 'Enter'}),
                                    ('nav_goto', {'url': 'https://example.test/'}),
                                    ('tabs', {'action': 'select', 'tabId': 7}),
                                    ('dialog_handle', {'action': 'accept'}),
                                    ('form_fill', {'fields': [{'ref': 'e3', 'value': 'synthetic'}]})):
                for identifier in ('first', 'again'):
                    self.primary_call(journal, 'mcp__tabagent__' + leaf, arguments, leaf + identifier)
            rows = journal.load()['operations']
            self.assertEqual(len(rows), 15)
            self.assertTrue(all(row['status'] == 'completed' for row in rows))
            # A UI action that returned an error was seen by the primary; it
            # may retry the same element (for example after a re-snapshot).
            failed = {'tool_name': 'mcp__tabagent__act_click', 'tool_input': {'ref': 'e9'},
                      'tool_use_id': 'failed-click'}
            journal.observe_hook({**failed, 'hook_event_name': 'PreToolUse'})
            journal.observe_hook({**failed, 'hook_event_name': 'PostToolUseFailure', 'error': 'stale ref'})
            self.primary_call(journal, 'mcp__tabagent__act_click', {'ref': 'e9'}, 'retry-click')
            self.assertEqual([row['status'] for row in journal.load()['operations']][-2:], ['failed', 'completed'])

    def test_tabagent_click_still_needs_reconciliation_after_an_uncertain_crash(self):
        # Exempting UI actions from repeat dedupe must not exempt them from
        # crash reconciliation: an unanswered click still blocks mutations.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.observe_hook({'tool_name': 'mcp__tabagent__act_click', 'tool_input': {'ref': 'e45'},
                'tool_use_id': 'crashed-click', 'hook_event_name': 'PreToolUse'})
            with self.assertRaises(bridge.ReconciliationRequired):
                journal.observe_hook({'tool_name': 'mcp__tabagent__act_click', 'tool_input': {'ref': 'e45'},
                    'tool_use_id': 'after-crash', 'hook_event_name': 'PreToolUse'})
            with self.assertRaises(bridge.ReconciliationRequired):
                journal.execute('mcp__tabagent__act_click', {'ref': 'e45'}, lambda: 'blind-replay')
            # Reads stay available so the model can inspect the page.
            self.primary_call(journal, 'mcp__tabagent__page_snapshot', {'mode': 'interactive'}, 'inspect')
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['started'])

    def test_tabagent_repeated_click_runs_again_through_the_bridge(self):
        # The Codex path executes through HandoffJournal.execute: a completed
        # click must run again instead of returning the stale first receipt.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            clicks = []
            for _ in range(2):
                journal.execute('mcp__tabagent__act_click', {'ref': 'e45'},
                                lambda: clicks.append(1) or {'content': [{'type': 'text', 'text': 'ok'}]})
            self.assertEqual(len(clicks), 2)
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['completed', 'completed'])
            submits = []
            for _ in range(2):
                journal.execute('mcp__tabagent__form_submit', {'ref': 'e3'},
                                lambda: submits.append(1) or {'content': [{'type': 'text', 'text': 'ok'}]})
            self.assertEqual(len(submits), 1)

    def test_tabagent_captcha_and_handoff_repeat_and_stay_journaled(self):
        # nolanmak/tabagent#61: "retry once" after CAPTCHA_UNSOLVED and a new
        # handoff after the owner cancelled are new, intended actions.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            for leaf, arguments in (('captcha_solve', {'tabId': 7}),
                                    ('auth_handoff', {'tabId': 7, 'reason': 'Scan your ID'})):
                self.assertFalse(bridge.read_only_operation('mcp__tabagent__' + leaf, arguments))
                self.assertTrue(bridge.repeatable_operation('mcp__tabagent__' + leaf))
                for identifier in ('first', 'again'):
                    self.primary_call(journal, 'mcp__tabagent__' + leaf, arguments, leaf + identifier)
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['completed'] * 4)

    def test_tabagent_repeated_identical_form_submit_is_still_blocked(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            self.primary_call(journal, 'mcp__tabagent__form_submit', {'ref': 'e3'}, 'submit-1')
            before = journal.path.read_bytes()
            with self.assertRaises(bridge.CompletedOperation):
                journal.observe_hook({'tool_name': 'mcp__tabagent__form_submit', 'tool_input': {'ref': 'e3'},
                    'tool_use_id': 'submit-2', 'hook_event_name': 'PreToolUse'})
            self.assertEqual(journal.path.read_bytes(), before)
            # A different form is a different operation.
            self.primary_call(journal, 'mcp__tabagent__form_submit', {'ref': 'e8'}, 'submit-3')

    def test_issue_2519_browser_sequence_completes_without_stranding(self):
        # The recorded #2519 turn: snapshot, click the Comment button, read the
        # page, scroll to the same ref, click it again, then repeat an earlier
        # identical page_find. The second click and the repeated read were
        # refused as "already completed"; every call below must now run.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            sequence = [
                ('tabs', {'action': 'new', 'url': 'https://example.test/search'}),
                ('extract_links', {'filter': '/in/', 'limit': 20}),
                ('nav_goto', {'url': 'https://example.test/activity', 'waitUntil': 'load'}),
                ('page_markdown', {'maxChars': 2500}),
                ('act_scroll', {'dy': 1600}),
                ('page_snapshot', {'mode': 'interactive', 'maxTokens': 3000}),
                ('act_click', {'ref': 'e45'}),
                ('page_find', {'by': 'text', 'value': 'Add a comment'}),
                ('page_find', {'by': 'role', 'value': 'textbox'}),
                ('page_snapshot', {'mode': 'interactive', 'diff': True, 'maxTokens': 1500}),
                ('page_find', {'by': 'role', 'value': 'button', 'name': 'Comment'}),
                ('act_scroll', {'ref': 'e45'}),
                ('act_click', {'ref': 'e45'}),
                ('page_find', {'by': 'role', 'value': 'textbox'}),
                ('act_type', {'ref': 'e9', 'text': 'synthetic comment'}),
                ('page_snapshot', {'mode': 'interactive', 'maxTokens': 3000}),
                ('act_click', {'ref': 'e50'}),
                ('tabs', {'action': 'list'}),
                ('tabs', {'action': 'close', 'tabId': 7}),
            ]
            for index, (leaf, arguments) in enumerate(sequence):
                with self.subTest(step=index, tool=leaf):
                    self.primary_call(journal, 'mcp__tabagent__' + leaf, arguments, 'step-%d' % index)
            rows = journal.load()['operations']
            self.assertTrue(all(row['status'] == 'completed' for row in rows))
            self.assertEqual([row['tool'].split('__')[-1] for row in rows],
                             ['tabs', 'nav_goto', 'act_scroll', 'act_click', 'act_scroll',
                              'act_click', 'act_type', 'act_click', 'tabs'])
            # Ordinary mutations after the browser work still go through.
            self.primary_call(journal, 'Bash', {'command': 'synthetic-cli create'}, 'after-browser')

    def test_denied_pre_tool_use_never_leaves_a_row_that_blocks_later_calls(self):
        submit = {'tool_name': 'mcp__tabagent__form_submit', 'tool_input': {'ref': 'e3'}}
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            self.primary_call(journal, submit['tool_name'], submit['tool_input'], 'submit-1')
            failed = {'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli submit'},
                      'tool_use_id': 'failed'}
            journal.observe_hook({**failed, 'hook_event_name': 'PreToolUse'})
            journal.observe_hook({**failed, 'hook_event_name': 'PostToolUseFailure', 'error': 'exit 1'})
            before = journal.path.read_bytes()
            denials = [
                (bridge.CompletedOperation, {**submit, 'tool_use_id': 'dup-submit'}),
                (bridge.ReconciliationRequired, {**failed, 'tool_use_id': 'blind-retry'}),
                (bridge.Denied, {**submit, 'tool_use_id': ''}),
            ]
            for error, event in denials:
                with self.subTest(event=event['tool_use_id']):
                    with self.assertRaises(error):
                        journal.observe_hook({**event, 'hook_event_name': 'PreToolUse'})
                    self.assertEqual(journal.path.read_bytes(), before)
                    # Should a Post event ever follow the denied call, it
                    # cannot create or resolve a row either.
                    for phase in ('PostToolUse', 'PostToolUseFailure'):
                        with self.assertRaises(bridge.Denied):
                            journal.observe_hook({**event, 'hook_event_name': phase,
                                                  'tool_response': 'late', 'error': 'denied'})
                        self.assertEqual(journal.path.read_bytes(), before)
            # Later reads and mutations, including UI repeats, all proceed.
            self.primary_call(journal, 'mcp__tabagent__page_find', {'by': 'role', 'value': 'textbox'}, 'read')
            self.primary_call(journal, 'mcp__tabagent__act_click', {'ref': 'e45'}, 'click-1')
            self.primary_call(journal, 'mcp__tabagent__act_click', {'ref': 'e45'}, 'click-2')
            self.primary_call(journal, 'Bash', {'command': 'synthetic-cli other'}, 'other')
            self.assertFalse(any(row['status'] == 'started' for row in journal.load()['operations']))

    def test_denied_hook_cli_call_leaves_journal_usable(self):
        # The same contract through the installed --handoff-hook entry point:
        # a duplicate submit exits 2 (deny) and the next calls still pass.
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'operations.json'
            def hook(event):
                return subprocess.run([sys.executable, '-I', str(SPEC.origin), '--handoff-hook', str(path)],
                                      input=json.dumps(event), capture_output=True, text=True)
            submit = {'tool_name': 'mcp__tabagent__form_submit', 'tool_input': {'ref': 'e3'}}
            for event in ({**submit, 'tool_use_id': 's1', 'hook_event_name': 'PreToolUse'},
                          {**submit, 'tool_use_id': 's1', 'hook_event_name': 'PostToolUse', 'tool_response': 'ok'}):
                self.assertEqual(hook(event).returncode, 0)
            denied = hook({**submit, 'tool_use_id': 's2', 'hook_event_name': 'PreToolUse'})
            self.assertEqual(denied.returncode, 2)
            self.assertIn('already completed', denied.stderr)
            for identifier in ('c1', 'c2'):
                click = {'tool_name': 'mcp__tabagent__act_click', 'tool_input': {'ref': 'e45'},
                         'tool_use_id': identifier}
                self.assertEqual(hook({**click, 'hook_event_name': 'PreToolUse'}).returncode, 0)
                self.assertEqual(hook({**click, 'hook_event_name': 'PostToolUse',
                                       'tool_response': 'ok'}).returncode, 0)
            read = {'tool_name': 'mcp__tabagent__page_find', 'tool_input': {'by': 'role', 'value': 'textbox'},
                    'tool_use_id': 'r1', 'hook_event_name': 'PreToolUse'}
            self.assertEqual(hook(read).returncode, 0)

    def test_operator_reconciliation_records_observed_completion_without_replay(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.execute('mcp__fixture__create', {}, lambda: {'isError': True})
            fingerprint = journal.inspect()[0]['fingerprint']
            result = {'content': [{'type': 'text', 'text': 'synthetic-created'}]}
            journal.reconcile({'index': 0, 'fingerprint': fingerprint, 'outcome': 'completed',
                'evidence': 'Synthetic service lookup confirms the created object.', 'result': result})
            def forbidden():
                self.fail('reconciled effect must not execute again')
            restarted = bridge.HandoffJournal(journal.path)
            self.assertEqual(restarted.execute('mcp__fixture__create', {}, forbidden), result)
            self.assertEqual(restarted.load()['operations'][0]['reconciliation']['outcome'], 'completed')
            with self.assertRaises(bridge.Denied):
                restarted.reconcile({'index': 0, 'fingerprint': fingerprint, 'outcome': 'not_applied',
                    'evidence': 'Stale conflicting decision.'})

    def test_operator_verified_absence_allows_one_new_attempt_and_retains_history(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.execute('mcp__fixture__create', {}, lambda: {'isError': True})
            journal.reconcile({'index': 0, 'fingerprint': journal.inspect()[0]['fingerprint'],
                'outcome': 'not_applied', 'evidence': 'Synthetic service confirms request was rejected before commit.'})
            result = {'content': [{'type': 'text', 'text': 'synthetic-retry-created'}]}
            count = []
            def apply():
                count.append(1)
                return result
            self.assertEqual(journal.execute('mcp__fixture__create', {}, apply), result)
            self.assertEqual(journal.execute('mcp__fixture__create', {}, apply), result)
            self.assertEqual(count, [1])
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['not_applied', 'completed'])

    def test_reconciliation_rejects_active_request_stale_state_and_missing_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.execute('mcp__fixture__create', {}, lambda: {'isError': True})
            decision = {'index': 0, 'fingerprint': journal.inspect()[0]['fingerprint'],
                'outcome': 'not_applied', 'evidence': 'Synthetic authoritative lookup.'}
            before = journal.path.read_bytes()
            marker = journal.path.with_suffix('.active')
            marker.write_text('synthetic-running')
            with self.assertRaises(bridge.Denied):
                journal.reconcile(decision)
            marker.unlink()
            for invalid in [dict(decision, fingerprint='stale'), dict(decision, evidence=''),
                    dict(decision, index=True), dict(decision, outcome='completed'),
                    dict(decision, outcome='completed', result={'isError': True}),
                    dict(decision, outcome='unknown')]:
                with self.assertRaises(bridge.Denied):
                    journal.reconcile(invalid)
                self.assertEqual(journal.path.read_bytes(), before)

    def test_reconciliation_serializes_with_launcher_and_rejects_untrusted_locks(self):
        import fcntl
        import os
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.execute('mcp__fixture__create', {}, lambda: {'isError': True})
            decision = {'index': 0, 'fingerprint': journal.inspect()[0]['fingerprint'],
                'outcome': 'not_applied', 'evidence': 'Synthetic authoritative lookup.'}
            before = journal.path.read_bytes()
            lock = journal.path.with_suffix('.lifecycle-lock')
            descriptor = os.open(lock, os.O_CREAT | os.O_RDWR, 0o600)
            try:
                fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with self.assertRaises(bridge.Denied):
                    journal.reconcile(decision)
            finally:
                os.close(descriptor)
            lock.unlink()
            outside = Path(tmp) / 'outside'
            outside.write_text('SYNTHETIC_UNCHANGED')
            lock.symlink_to(outside)
            with self.assertRaises((bridge.Denied, OSError)):
                journal.reconcile(decision)
            self.assertEqual(outside.read_text(), 'SYNTHETIC_UNCHANGED')
            self.assertEqual(journal.path.read_bytes(), before)

    def test_permission_refused_primary_call_does_not_wedge_later_calls(self):
        # Claude Code fires PreToolUse, then PermissionRequest (which carries no
        # tool_use_id) for a call outside --allowedTools, and in -p mode the
        # request is refused with no Post hook. The refused call never ran, so
        # it must not leave a "started" row that blocks every later call.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            refused = {'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli status 1'},
                'tool_use_id': 'synthetic-refused', 'hook_event_name': 'PreToolUse'}
            journal.observe_hook(refused)
            permission = {k: v for k, v in refused.items() if k != 'tool_use_id'}
            journal.observe_hook(dict(permission, hook_event_name='PermissionRequest'))
            later = {'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli create'},
                'tool_use_id': 'synthetic-later', 'hook_event_name': 'PreToolUse'}
            journal.observe_hook(later)
            journal.observe_hook(dict(later, hook_event_name='PostToolUse', tool_response='synthetic-created'))
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['refused', 'completed'])
            # A late result for the refused call conflicts with the refusal.
            with self.assertRaises(bridge.Denied):
                journal.observe_hook(dict(refused, hook_event_name='PostToolUse', tool_response='late'))
            # The refused call never ran, so a handoff may run it afresh.
            self.assertEqual(journal.execute('Bash', {'command': 'synthetic-cli status 1'},
                lambda: 'synthetic-ran'), 'synthetic-ran')

    def test_failed_primary_call_unblocks_other_calls_but_not_a_blind_handoff_retry(self):
        # A primary call that exits non-zero (e.g. an HTTP 422 from a service)
        # is seen by the primary, so it is no longer in flight and must not
        # block every later call in the turn. Its effect is still uncertain,
        # so a handoff may not silently re-run that same operation.
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            failed = {'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli submit'},
                'tool_use_id': 'synthetic-failed', 'hook_event_name': 'PreToolUse'}
            journal.observe_hook(failed)
            journal.observe_hook(dict(failed, hook_event_name='PostToolUseFailure', error='exit 1'))
            later = {'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli other'},
                'tool_use_id': 'synthetic-later', 'hook_event_name': 'PreToolUse'}
            journal.observe_hook(later)
            journal.observe_hook(dict(later, hook_event_name='PostToolUse', tool_response='synthetic-ok'))
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['failed', 'completed'])
            # The identical operation is still never replayed without reconciliation.
            with self.assertRaises(bridge.ReconciliationRequired):
                journal.observe_hook(dict(failed, tool_use_id='synthetic-retry'))
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.observe_hook(dict(failed))
            journal.observe_hook(dict(failed, hook_event_name='PostToolUseFailure', error='exit 1'))
            with self.assertRaises(bridge.ReconciliationRequired):
                journal.execute('Bash', {'command': 'synthetic-cli submit'}, lambda: 'blind-retry')

    def test_permission_request_only_clears_a_started_call_with_identical_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.observe_hook({'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli create'},
                'tool_use_id': 'synthetic-running', 'hook_event_name': 'PreToolUse'})
            journal.observe_hook({'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli other'},
                'hook_event_name': 'PermissionRequest'})
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['started'])
            with self.assertRaises(bridge.ReconciliationRequired):
                journal.observe_hook({'tool_name': 'Bash', 'tool_input': {'command': 'synthetic-cli next'},
                    'tool_use_id': 'synthetic-next', 'hook_event_name': 'PreToolUse'})

    def test_reconciled_absence_allows_primary_retry_but_blocks_late_old_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            event = {'tool_name': 'mcp__fixture__create', 'tool_input': {},
                'tool_use_id': 'synthetic-old', 'hook_event_name': 'PreToolUse'}
            journal.observe_hook(event)
            journal.reconcile({'index': 0, 'fingerprint': journal.inspect()[0]['fingerprint'],
                'outcome': 'not_applied', 'evidence': 'Synthetic service confirms absence.'})
            before = journal.path.read_bytes()
            with self.assertRaises(bridge.Denied):
                journal.observe_hook(dict(event, hook_event_name='PostToolUse', tool_response='stale'))
            self.assertEqual(journal.path.read_bytes(), before)
            journal.observe_hook(dict(event, tool_use_id='synthetic-new'))
            journal.observe_hook(dict(event, tool_use_id='synthetic-new', hook_event_name='PostToolUse',
                tool_response='synthetic-created'))
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['not_applied', 'completed'])

    def test_reconciliation_cli_keeps_private_payloads_out_of_errors_and_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.execute('mcp__fixture__create', {'body': 'SYNTHETIC_PRIVATE_BODY'}, lambda: {'isError': True})
            command = [sys.executable, str(SPEC.origin)]
            status = subprocess.run(command + ['--handoff-status', str(journal.path)], capture_output=True, text=True)
            self.assertEqual(status.returncode, 0, status.stderr)
            self.assertNotIn('SYNTHETIC_PRIVATE_BODY', status.stdout + status.stderr)
            decision = {'index': 0, 'fingerprint': json.loads(status.stdout)[0]['fingerprint'],
                'outcome': 'not_applied', 'evidence': 'Synthetic authoritative lookup.'}
            outcome = subprocess.run(command + ['--handoff-reconcile', str(journal.path)],
                input=json.dumps(decision), capture_output=True, text=True)
            self.assertEqual(outcome.returncode, 0, outcome.stderr)
            invalid = subprocess.run(command + ['--handoff-reconcile', str(journal.path)],
                input='SYNTHETIC_PRIVATE_BODY', capture_output=True, text=True)
            self.assertNotEqual(invalid.returncode, 0)
            self.assertNotIn('SYNTHETIC_PRIVATE_BODY', invalid.stdout + invalid.stderr)

    def test_memory_reconciliation_reads_stay_fresh_while_writes_are_uncertain(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);workspace=root/'workspace';workspace.mkdir()
            path=root/'handoff.json'
            journal=bridge.HandoffJournal(path)
            with self.assertRaises(ConnectionError):
                journal.execute('mcp__memory__memory_write',{'body':'Synthetic'},
                    lambda: (_ for _ in ()).throw(ConnectionError('uncertain')))
            policy=bridge.Policy({'cwd':str(workspace),'read_roots':[str(workspace)],
                'write_roots':[],'allowed_tools':['mcp__memory__*'],'handoff_path':str(path)})
            server=bridge.Server(policy)
            calls=[]
            def read(name, arguments):
                calls.append(name)
                return {'content':[{'type':'text','text':str(len(calls))}]}
            server.execute=read
            for leaf in ['memory_search','memory_recent','search_conversation_history',
                         'read_conversation_thread','search_messages','conversation_stats',
                         'search_notes']:
                name='mcp__memory__'+leaf
                self.assertNotEqual(server.call(name,{}),server.call(name,{}))
                journal.observe_hook({'hook_event_name':'PreToolUse','tool_use_id':'read-'+leaf,
                    'tool_name':name,'tool_input':{}})
            for leaf in ['memory_write','memory_delete','memory_unknown']:
                with self.assertRaises(bridge.ReconciliationRequired):
                    server.call('mcp__memory__'+leaf,{})
            self.assertEqual(len(calls),14)
            self.assertEqual(len(journal.load()['operations']),1)

    def test_discovery_and_memory_reads_work_through_hook_with_uncertain_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = bridge.HandoffJournal(Path(tmp) / 'operations.json')
            journal.save({'version': 1, 'operations': [{'tool': 'mcp__fixture__write',
                'arguments': {}, 'status': 'started'}]})
            original = journal.path.read_bytes()
            for name, arguments in [('ToolSearch', {'query': 'select:mcp__memory__search_conversation_history'}),
                                    ('mcp__memory__search_conversation_history', {'query': 'synthetic'}),
                                    ('mcp__memory__read_conversation_thread', {'thread_id': 'synthetic'})]:
                for phase in ('PreToolUse', 'PostToolUse', 'PostToolUseFailure'):
                    event = {'tool_name': name, 'tool_input': arguments, 'tool_use_id': 'synthetic-read',
                        'hook_event_name': phase, 'tool_response': {'content': []}}
                    result = subprocess.run([sys.executable, '-I', str(SPEC.origin), '--handoff-hook',
                        str(journal.path)], input=json.dumps(event), capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(journal.path.read_bytes(), original)
            for name in ('mcp__fixture__ToolSearch', 'ToolSearchAndWrite', 'Write'):
                with self.assertRaises(bridge.ReconciliationRequired):
                    journal.observe_hook({'tool_name': name, 'tool_input': {},
                        'tool_use_id': 'synthetic-write', 'hook_event_name': 'PreToolUse'})

    def test_uncertain_write_allows_fresh_reconciliation_reads_but_no_more_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);workspace=root/'workspace';workspace.mkdir()
            journal=bridge.HandoffJournal(root/'handoff.json')
            def uncertain():
                raise ConnectionError('synthetic ambiguous outcome')
            with self.assertRaises(ConnectionError):
                journal.execute('Bash',{'command':'aa-gh issue create --title Synthetic'},uncertain)
            policy=bridge.Policy({'cwd':str(workspace),'read_roots':[str(workspace)],'write_roots':[],
                'allowed_tools':['Bash(augmentagent gmail *)','Bash(augmentagent repo-docs *)',
                                 'Bash(augmentagent finance *)','Bash(augmentagent calendar *)',
                                 'Bash(augmentagent meetup *)','Bash(augmentagent linkedin *)',
                                 'Bash(aa-gh issue *)','mcp__socialapi__*'],
                'handoff_path':str(root/'handoff.json')})
            server=bridge.Server(policy)
            calls=[]
            def read_result(name, arguments):
                calls.append((name,arguments))
                return {'content':[{'type':'text','text':str(len(calls))}]}
            server.execute=read_result
            commands=['augmentagent gmail search --query Synthetic','aa-gh issue list --search Synthetic',
                      'augmentagent repo-docs list --source synthetic',
                      'augmentagent finance status',
                      'augmentagent finance transactions --start 2026-01-01',
                      'augmentagent finance summary',
                      'augmentagent calendar list-events --days 1',
                      'augmentagent meetup events code-coffee-philly',
                      'augmentagent linkedin recent-dms --limit 3']
            for command in commands:
                first=server.call('Bash',{'command':command})
                second=server.call('Bash',{'command':command})
                self.assertNotEqual(first,second,'reconciliation reads must not return stale receipts')
            server.call('mcp__socialapi__get_post',{'id':'synthetic'})
            for command in ['aa-gh issue create --title Another',
                            'augmentagent gmail compose --body Synthetic',
                            'augmentagent finance connect --alias Synthetic',
                            'augmentagent calendar create-event --summary Synthetic',
                            'augmentagent linkedin dm --with Synthetic',
                            'augmentagent gmail search --query Synthetic; aa-gh issue create --title Another']:
                with self.subTest(command=command), self.assertRaises(bridge.Denied):
                    server.call('Bash',{'command':command})
            self.assertEqual(len(calls),19)
            response=server.dispatch({'method':'tools/call','params':{
                'name':'Bash','arguments':{'command':'aa-gh issue create --title PRIVATE_SYNTHETIC_TITLE'}}})
            self.assertTrue(response['isError'])
            text=response['content'][0]['text']
            self.assertIn('read-only tools',text)
            self.assertIn('uncertain outcome',text)
            self.assertNotIn('PRIVATE_SYNTHETIC_TITLE',text)

    def test_gmail_attachment_download_waits_for_uncertain_mutation_reconciliation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); workspace = root / 'workspace'; workspace.mkdir()
            journal = bridge.HandoffJournal(root / 'handoff.json')
            with self.assertRaises(ConnectionError):
                journal.execute('mcp__fixture__create', {},
                    lambda: (_ for _ in ()).throw(ConnectionError('synthetic uncertain effect')))
            policy = bridge.Policy({'cwd': str(workspace), 'read_roots': [str(workspace)],
                'write_roots': [str(workspace)],
                'allowed_tools': ['Bash(augmentagent gmail get-attachment *)'],
                'handoff_path': str(journal.path)})
            server = bridge.Server(policy)
            executed = []
            server.execute = lambda name, arguments: executed.append(arguments) or {'content': []}
            for suffix in ('', ' --out '+str(workspace / 'attachment.pdf')):
                with self.subTest(suffix=suffix), self.assertRaises(bridge.ReconciliationRequired):
                    server.call('Bash', {'command':
                        'augmentagent gmail get-attachment --message-id synthetic'+suffix})
            self.assertEqual(executed, [])
            self.assertEqual([row['status'] for row in journal.load()['operations']], ['started'])

    def test_primary_read_hooks_do_not_create_uncertain_mutation_receipts(self):
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'handoff.json'
            journal=bridge.HandoffJournal(path)
            for index, command in enumerate([
                    'augmentagent repo-docs sources', 'augmentagent finance status',
                    'augmentagent finance transactions --start 2026-01-01',
                    'augmentagent finance summary', 'augmentagent calendar list-events --days 1',
                    'augmentagent meetup events code-coffee-philly',
                    'augmentagent linkedin recent-dms --limit 3']):
                journal.observe_hook({'hook_event_name':'PreToolUse',
                    'tool_use_id':f'synthetic-read-{index}', 'tool_name':'Bash',
                    'tool_input':{'command':command}})
                self.assertFalse(path.exists(), command)

    def test_claude_hook_records_before_execution_and_codex_reuses_result(self):
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'handoff.json'
            event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-call-1',
                'tool_name':'mcp__fixture__create_issue','tool_input':{'title':'Synthetic'}}
            journal=bridge.HandoffJournal(path)
            journal.observe_hook(event)
            state=json.loads(path.read_text())
            self.assertEqual(state['operations'][0]['status'],'started')
            result={'content':[{'type':'text','text':'synthetic-issue-42'}]}
            journal.observe_hook(dict(event,hook_event_name='PostToolUse',tool_response=result))
            def forbidden():
                self.fail('Codex must not repeat completed Claude operation')
            self.assertEqual(bridge.HandoffJournal(path).execute(event['tool_name'],event['tool_input'],forbidden),result)

    def test_claude_failed_tool_remains_uncertain_and_unmatched_result_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
            event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-call-1',
                'tool_name':'mcp__fixture__create_issue','tool_input':{'title':'Synthetic'}}
            with self.assertRaises(bridge.Denied):
                journal.observe_hook(dict(event,hook_event_name='PostToolUse',tool_response='unknown'))
            journal.observe_hook(event)
            journal.observe_hook(dict(event,hook_event_name='PostToolUseFailure',error='synthetic error'))
            with self.assertRaisesRegex(bridge.Denied,'reconciliation'):
                journal.execute(event['tool_name'],event['tool_input'],lambda:None)

    def test_primary_new_tool_id_cannot_repeat_a_completed_external_action(self):
        operations=[('mcp__fixture__create_issue',{'title':'Synthetic'}),
                    ('Bash',{'command':'aa-gh issue create --title Synthetic'}),
                    ('Bash',{'command':'augmentagent gmail compose --body Synthetic'})]
        for name, arguments in operations:
            with self.subTest(tool=name), tempfile.TemporaryDirectory() as tmp:
                journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
                event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-first',
                    'tool_name':name,'tool_input':arguments}
                journal.observe_hook(event)
                journal.observe_hook(dict(event,hook_event_name='PostToolUse',tool_response='synthetic-created'))
                before=journal.path.read_bytes()
                retry=dict(event,tool_use_id='synthetic-retry')
                with self.assertRaisesRegex(bridge.Denied,'completed'):
                    journal.observe_hook(retry)
                self.assertEqual(journal.path.read_bytes(),before)
                hook=subprocess.run([sys.executable,'-I',str(Path(bridge.__file__)),
                    '--handoff-hook',str(journal.path)],input=json.dumps(retry),text=True,capture_output=True)
                self.assertEqual(hook.returncode,2)
                self.assertIn('already completed',hook.stderr)
                self.assertNotIn('Synthetic',hook.stderr)
                self.assertEqual(hook.stdout,'')
                # A separately identified user request is not deduplicated with
                # this one merely because the requested action is identical.
                fresh=bridge.HandoffJournal(Path(tmp)/'another-request.json')
                fresh.observe_hook(retry)
                self.assertEqual(len(fresh.load()['operations']),1)

    def test_failed_post_tool_checkpoint_stays_uncertain_and_is_never_replayed(self):
        # #1039 C3, through the shipped --handoff-hook entry point.
        import fcntl
        import os
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'operations.json'
            def hook(event):
                return subprocess.run([sys.executable,'-I',str(Path(bridge.__file__)),'--handoff-hook',str(path)],
                    input=json.dumps(event),text=True,capture_output=True)
            def status():
                return [row['status'] for row in json.loads(path.read_text())['operations']]
            event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-call-1',
                'tool_name':'mcp__fixture__send','tool_input':{'to':'synthetic'}}
            self.assertEqual(hook(event).returncode,0)
            finished=dict(event,hook_event_name='PostToolUse',
                tool_response={'content':[{'type':'text','text':'synthetic-receipt'}]})
            # The journal lock is held elsewhere.
            with open(str(path)+'.lock','a') as lock:
                fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
                busy=hook(finished)
            self.assertEqual(busy.returncode,2)
            self.assertIn('reconciliation required',busy.stderr)
            self.assertNotIn('synthetic',busy.stderr)
            self.assertEqual(status(),['started'])
            # The completion receipt cannot be written (root ignores directory modes).
            if os.geteuid()!=0:
                os.chmod(tmp,0o500)
                try:
                    unwritable=hook(finished)
                finally:
                    os.chmod(tmp,0o700)
                self.assertEqual(unwritable.returncode,2)
                self.assertEqual(status(),['started'])
            # A failed tool is not evidence that its effect is absent: it is
            # recorded as failed (no longer in flight), never as absent.
            self.assertEqual(hook(dict(event,hook_event_name='PostToolUseFailure',error='synthetic')).returncode,0)
            self.assertEqual(status(),['failed'])
            before=path.read_bytes()
            # Neither provider replays it: Claude's retry is blocked...
            self.assertEqual(hook(dict(event,tool_use_id='synthetic-retry')).returncode,2)
            # ...and Codex's broker refuses before running the effect.
            def forbidden():
                self.fail('an uncertain operation must not be replayed')
            with self.assertRaises(bridge.ReconciliationRequired):
                bridge.HandoffJournal(path).execute(event['tool_name'],event['tool_input'],forbidden)
            self.assertEqual(path.read_bytes(),before)
            self.assertEqual([row['status'] for row in bridge.HandoffJournal(path).inspect()],['failed'])

    def test_primary_can_rerun_a_local_build_after_editing_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
            event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-first',
                'tool_name':'Bash','tool_input':{'command':'cargo test --offline'}}
            journal.observe_hook(event)
            journal.observe_hook(dict(event,hook_event_name='PostToolUse',tool_response='passed'))
            journal.observe_hook(dict(event,tool_use_id='synthetic-after-edit'))
            self.assertEqual(len(journal.load()['operations']),2)

    def test_command_receipt_survives_quoting_spacing_and_timeout_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
            original={'command':'aa-gh issue create --title Synthetic','timeout':30}
            equivalent={'command':"aa-gh  issue create --title 'Synthetic'",'timeout':90}
            result={'content':[{'type':'text','text':'synthetic-created'}]}
            journal.execute('Bash',original,lambda:result)
            def forbidden():
                self.fail('equivalent command repeated external action')
            self.assertEqual(journal.execute('Bash',equivalent,forbidden),result)
            with self.assertRaises(bridge.CompletedOperation):
                journal.observe_hook({'hook_event_name':'PreToolUse','tool_use_id':'synthetic-retry',
                    'tool_name':'Bash','tool_input':equivalent})
            changed={'command':'aa-gh issue create --title Different'}
            different={'content':[{'type':'text','text':'synthetic-second'}]}
            self.assertEqual(journal.execute('Bash',changed,lambda:different),different)
            self.assertEqual(len(journal.load()['operations']),2)

    def test_later_uncertain_attempt_cannot_be_hidden_by_an_older_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
            event={'hook_event_name':'PreToolUse','tool_use_id':'synthetic-call-1',
                'tool_name':'mcp__fixture__update','tool_input':{'value':'Synthetic'}}
            journal.observe_hook(event)
            journal.observe_hook(dict(event,hook_event_name='PostToolUse',tool_response='first result'))
            # Historical journals may already contain a repeated attempt from
            # before primary hooks blocked identical completed actions.
            state=journal.load()
            state['operations'].append({'tool':event['tool_name'],'arguments':event['tool_input'],
                'primary_id':'synthetic-call-2','status':'started'})
            journal.save(state)
            with self.assertRaisesRegex(bridge.Denied,'reconciliation'):
                journal.execute(event['tool_name'],event['tool_input'],lambda:None)

    def test_server_reuses_external_receipt_but_refreshes_local_reads(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);workspace=root/'workspace';workspace.mkdir()
            config={'cwd':str(workspace),'read_roots':[str(workspace)],'write_roots':[],
                'allowed_tools':['Read','mcp__fixture__create_issue'],
                'handoff_path':str(root/'handoff.json')}
            calls=[]
            class Remote:
                def request(self, method, arguments):
                    calls.append(arguments)
                    return {'content':[{'type':'text','text':'synthetic-issue-42'}]}
            def server():
                instance=bridge.Server(bridge.Policy(config))
                instance.discovered=True
                instance.remotes={'fixture':Remote()}
                instance.remote_tools={'mcp__fixture__create_issue':('fixture','create_issue',{})}
                return instance
            first=server().call('mcp__fixture__create_issue',{'title':'Synthetic'})
            self.assertEqual(server().call('mcp__fixture__create_issue',{'title':'Synthetic'}),first)
            self.assertEqual(len(calls),1)
            (workspace/'note.txt').write_text('before')
            instance=server()
            self.assertEqual(instance.call('Read',{'file_path':'note.txt'}),'before')
            (workspace/'note.txt').write_text('after')
            self.assertEqual(instance.call('Read',{'file_path':'note.txt'}),'after')

    def test_handoff_state_cannot_be_in_model_read_scope(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(bridge.Denied,'outside model tool scopes'):
                bridge.Policy({'cwd':tmp,'read_roots':[tmp],'allowed_tools':['Read'],
                    'handoff_path':str(Path(tmp)/'handoff.json')})

    def test_reported_tool_error_leaves_uncertain_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal=bridge.HandoffJournal(Path(tmp)/'handoff.json')
            failure={'isError':True,'content':[{'type':'text','text':'synthetic error'}]}
            self.assertEqual(journal.execute('mcp__fixture__create',{},lambda:failure),failure)
            with self.assertRaisesRegex(bridge.Denied,'reconciliation'):
                journal.execute('mcp__fixture__create',{},lambda:None)

    def test_completed_external_operation_is_replayed_after_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'handoff.json'
            journal=bridge.HandoffJournal(path)
            calls=[]
            arguments={'title':'Synthetic issue','body':'Synthetic scope'}
            def create():
                calls.append('create')
                return {'content':[{'type':'text','text':'synthetic-issue-42'}]}
            expected=journal.execute('mcp__fixture__create_issue',arguments,create)
            restarted=bridge.HandoffJournal(path)
            actual=restarted.execute('mcp__fixture__create_issue',dict(reversed(list(arguments.items()))),create)
            self.assertEqual(actual,expected)
            self.assertEqual(calls,['create'])
            self.assertEqual(path.stat().st_mode & 0o777,0o600)

    def test_uncertain_external_result_blocks_replay_and_new_mutations(self):
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'handoff.json'
            journal=bridge.HandoffJournal(path)
            calls=[]
            def disconnected():
                calls.append('external effect')
                raise ConnectionError('synthetic connection dropped after accepting operation')
            with self.assertRaises(ConnectionError):
                journal.execute('mcp__fixture__create_issue',{'title':'Synthetic'},disconnected)
            restarted=bridge.HandoffJournal(path)
            for args in ({'title':'Synthetic'},{'title':'Another synthetic issue'}):
                with self.assertRaisesRegex(bridge.Denied,'reconciliation'):
                    restarted.execute('mcp__fixture__create_issue',args,disconnected)
            self.assertEqual(calls,['external effect'])

    def test_corrupt_or_symlink_journal_never_executes_operation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);path=root/'handoff.json'
            path.write_text('not valid json');path.chmod(0o600)
            def forbidden():
                self.fail('operation must not run with untrusted handoff state')
            with self.assertRaises(bridge.Denied):
                bridge.HandoffJournal(path).execute('Write',{'file_path':'note'},forbidden)
            path.unlink();path.symlink_to(root/'missing')
            with self.assertRaises(bridge.Denied):
                bridge.HandoffJournal(path).execute('Write',{'file_path':'note'},forbidden)


class RemoteToolsTests(unittest.TestCase):
    def test_stdio_proxy_preserves_results_and_does_not_expose_other_tools(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake = root / 'fake.py'
            fake.write_text("""import json,sys
for line in sys.stdin:
 v=json.loads(line)
 if 'id' not in v: continue
 m=v['method']
 if m=='initialize': r={'protocolVersion':'2024-11-05','capabilities':{'tools':{}},'serverInfo':{'name':'fixture','version':'1'}}
 elif m=='tools/list': r={'tools':[{'name':name,'description':'synthetic tool','inputSchema':{'type':'object','properties':{}}} for name in ['search','delete']]}
 elif m=='tools/call': r={'content':[{'type':'text','text':'REMOTE_FIXTURE_OK'}]}
 else: r={}
 print(json.dumps({'jsonrpc':'2.0','id':v['id'],'result':r}),flush=True)
""")
            policy = bridge.Policy({'cwd': tmp, 'allowed_tools': ['mcp__fixture__search'],
                'settings': {'mcpServers': {'fixture': {'command': sys.executable,
                                                   'args': ['-I', str(fake)]}}}})
            server = bridge.Server(policy)
            self.addCleanup(server.close)
            self.assertEqual([t['name'] for t in server.tools()], ['mcp__fixture__search'])
            result = server.dispatch({'method':'tools/call', 'params':{
                'name':'mcp__fixture__search','arguments':{}}})
            self.assertEqual(result['content'][0]['text'], 'REMOTE_FIXTURE_OK')
            denied = server.dispatch({'method':'tools/call', 'params':{
                'name':'mcp__fixture__delete','arguments':{}}})
            self.assertTrue(denied['isError'])
            server.close()
            self.assertTrue(all(remote.process.poll() is not None for remote in server.remotes.values()))

    def test_hung_stdio_initialization_times_out_and_reaps_child(self):
        import time
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            fake=root/'hang.py'
            fake.write_text("import time\ntime.sleep(60)\n")
            policy=bridge.Policy({'cwd':tmp,'allowed_tools':['mcp__fixture__search'],
                'settings':{'mcpServers':{'fixture':{'command':sys.executable,
                    'args':['-I',str(fake)],'timeout':0.1}}}})
            server=bridge.Server(policy);self.addCleanup(server.close)
            start=time.monotonic()
            with self.assertRaisesRegex(bridge.Readiness, 'JARVIS_READINESS:mcp_timeout'): server.tools()
            self.assertLess(time.monotonic()-start,3)

    def slow_fixture(self, root):
        fake = root / 'slow.py'
        fake.write_text("""import json,sys,time
for line in sys.stdin:
 v=json.loads(line)
 if 'id' not in v: continue
 m=v['method']
 if m=='initialize': r={'protocolVersion':'2024-11-05','capabilities':{'tools':{}},'serverInfo':{'name':'fixture','version':'1'}}
 elif m=='tools/list': r={'tools':[{'name':name,'inputSchema':{'type':'object','properties':{}}} for name in ['wait_human','search']]}
 elif m=='tools/call':
  time.sleep(0.6); r={'content':[{'type':'text','text':'SLOW_OK'}]}
 else: r={}
 print(json.dumps({'jsonrpc':'2.0','id':v['id'],'result':r}),flush=True)
""")
        return fake

    def test_declared_tool_timeout_outlasts_the_server_default_for_that_tool_only(self):
        # nolanmak/tabagent#61: auth_handoff waits for a person; only the
        # tools a server names get a longer wait than its 120 s-capped default.
        with tempfile.TemporaryDirectory() as tmp:
            fake = self.slow_fixture(Path(tmp))
            def server_with(tool_timeouts):
                policy = bridge.Policy({'cwd': tmp, 'allowed_tools': ['mcp__fixture__wait_human', 'mcp__fixture__search'],
                    'settings': {'mcpServers': {'fixture': {'command': sys.executable, 'args': ['-I', str(fake)],
                        'timeout': 0.3, 'toolTimeouts': tool_timeouts}}}})
                server = bridge.Server(policy)
                self.addCleanup(server.close)
                return server
            server = server_with({'wait_human': 5})
            result = server.dispatch({'method': 'tools/call', 'params': {'name': 'mcp__fixture__wait_human', 'arguments': {}}})
            self.assertEqual(result['content'][0]['text'], 'SLOW_OK')
            other = server_with({'wait_human': 5})
            timed_out = other.dispatch({'method': 'tools/call', 'params': {'name': 'mcp__fixture__search', 'arguments': {}}})
            self.assertTrue(timed_out['isError'])
            self.assertIn('JARVIS_READINESS:mcp_timeout', timed_out['content'][0]['text'])

    def test_declared_tool_timeouts_are_validated_and_capped(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake = self.slow_fixture(Path(tmp))
            def remote(tool_timeouts):
                policy = bridge.Policy({'cwd': tmp, 'allowed_tools': ['mcp__fixture__wait_human'],
                    'settings': {'mcpServers': {'fixture': {'command': sys.executable, 'args': ['-I', str(fake)],
                        'toolTimeouts': tool_timeouts}}}})
                client = bridge.Remote(policy.settings['mcpServers']['fixture'], policy)
                self.addCleanup(client.close)
                return client
            self.assertEqual(remote({'wait_human': 10 ** 6}).tool_timeout('wait_human'), bridge.MCP_TOOL_TIMEOUT_MAX)
            self.assertEqual(remote({'wait_human': 1995}).tool_timeout('wait_human'), 1995)
            self.assertEqual(remote({}).tool_timeout('wait_human'), 30)
            for bad in ({'wait_human': 0}, {'wait_human': 'long'}, {'wait_human': True}, ['wait_human']):
                with self.assertRaises(bridge.Denied):
                    remote(bad)

    def test_missing_declared_remote_tool_fails_readiness(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            fake=root/'empty.py'
            fake.write_text("""import json,sys
for line in sys.stdin:
 v=json.loads(line)
 if 'id' not in v: continue
 r={'protocolVersion':'2024-11-05'} if v['method']=='initialize' else {'tools':[]}
 print(json.dumps({'jsonrpc':'2.0','id':v['id'],'result':r}),flush=True)
""")
            policy=bridge.Policy({'cwd':tmp,'allowed_tools':['mcp__fixture__missing'],
                'settings':{'mcpServers':{'fixture':{'command':sys.executable,'args':['-I',str(fake)]}}}})
            server=bridge.Server(policy);self.addCleanup(server.close)
            with self.assertRaisesRegex(bridge.Readiness, 'JARVIS_READINESS:mcp_tools'):
                server.dispatch({'method':'initialize','params':{}})

    def test_missing_mcp_binary_reports_sanitized_readiness_not_unsupported_method(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);config=root/'policy.json'
            config.write_text(json.dumps({'cwd':str(root),'allowed_tools':['mcp__fixture__search'],
                'settings':{'mcpServers':{'fixture':{'command':str(root/'PRIVATE_SYNTHETIC_BINARY'),
                    'env':{'SYNTHETIC_SECRET':'PRIVATE_SYNTHETIC_TOKEN'}}}}}));config.chmod(0o600)
            request=json.dumps({'jsonrpc':'2.0','id':1,'method':'initialize'})+'\n'
            result=subprocess.run([sys.executable,str(SPEC.origin),str(config)],input=request,
                text=True,capture_output=True,timeout=5)
            self.assertEqual(result.returncode,0,result.stderr)
            response=json.loads(result.stdout)
            self.assertEqual(response['error']['code'],-32001)
            self.assertIn('JARVIS_READINESS:mcp_start',response['error']['message'])
            self.assertNotIn('PRIVATE_SYNTHETIC',result.stdout+result.stderr)

    def test_http_proxy_carries_session_and_auth_without_replaying_requests(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        import threading
        received = []
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args): pass
            def do_POST(self):
                msg = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                received.append((msg['method'], self.headers.get('Authorization'),
                                 self.headers.get('Mcp-Session-Id')))
                if 'id' not in msg:
                    self.send_response(202); self.end_headers(); return
                result = {'content':[{'type':'text','text':'HTTP_FIXTURE_OK'}]}
                if msg['method']=='initialize':
                    result = {'protocolVersion':'2025-03-26','capabilities':{'tools':{}},
                              'serverInfo':{'name':'fixture','version':'1'}}
                elif msg['method']=='tools/list':
                    result = {'tools':[{'name':'lookup','inputSchema':{'type':'object','properties':{}}}]}
                data=json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}).encode()
                self.send_response(200)
                self.send_header('Content-Type','application/json')
                self.send_header('Mcp-Session-Id','synthetic-session')
                self.send_header('Content-Length',str(len(data))); self.end_headers()
                self.wfile.write(data)
        httpd=ThreadingHTTPServer(('127.0.0.1',0),Handler)
        thread=threading.Thread(target=httpd.serve_forever,daemon=True);thread.start()
        self.addCleanup(httpd.server_close);self.addCleanup(httpd.shutdown)
        with tempfile.TemporaryDirectory() as tmp:
            policy=bridge.Policy({'cwd':tmp,'allowed_tools':['mcp__fixture__lookup'],
                'environment':{'SYNTHETIC_API_KEY':'synthetic-token'},
                'settings':{'mcpServers':{'fixture':{
                    'type':'http','url':f'http://127.0.0.1:{httpd.server_port}/mcp',
                    'headers':{'Authorization':'Bearer ${SYNTHETIC_API_KEY}'}}}}})
            server=bridge.Server(policy);self.addCleanup(server.close)
            server.tools()
            result=server.dispatch({'method':'tools/call','params':{
                'name':'mcp__fixture__lookup','arguments':{}}})
            self.assertEqual(result['content'][0]['text'],'HTTP_FIXTURE_OK')
        self.assertEqual(sum(method=='tools/call' for method,_,_ in received),1)
        self.assertTrue(all(auth=='Bearer synthetic-token' for _,auth,_ in received))
        self.assertTrue(all(session=='synthetic-session' for method,_,session in received if method!='initialize'))

    def test_http_timeout_is_diagnosed_without_retry_or_clearing_uncertain_effect(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        import threading
        for phase in ['initialize','tools/call']:
            received=[]
            release=threading.Event()
            class Handler(BaseHTTPRequestHandler):
                def log_message(self,*args): pass
                def do_POST(self):
                    request=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                    method=request['method'];received.append(method)
                    if method==phase:
                        release.wait(2);return
                    if 'id' not in request:
                        self.send_response(202);self.end_headers();return
                    result=({'protocolVersion':'2025-03-26','capabilities':{'tools':{}},
                             'serverInfo':{'name':'fixture','version':'1'}} if method=='initialize'
                            else {'tools':[{'name':'create','inputSchema':{'type':'object','properties':{}}}]})
                    data=json.dumps({'jsonrpc':'2.0','id':request['id'],'result':result}).encode()
                    self.send_response(200);self.send_header('Content-Type','application/json')
                    self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)
            httpd=ThreadingHTTPServer(('127.0.0.1',0),Handler)
            threading.Thread(target=httpd.serve_forever,daemon=True).start()
            try:
                with self.subTest(phase=phase), tempfile.TemporaryDirectory() as tmp:
                    root=Path(tmp);workspace=root/'workspace';workspace.mkdir()
                    journal=root/'handoff.json'
                    policy=bridge.Policy({'cwd':str(workspace),'allowed_tools':['mcp__fixture__create'],
                        'handoff_path':str(journal),
                        'settings':{'mcpServers':{'fixture':{'type':'http','timeout':0.05,
                            'url':f'http://127.0.0.1:{httpd.server_port}/mcp'}}}})
                    server=bridge.Server(policy)
                    try:
                        with self.assertRaisesRegex(bridge.Readiness,'JARVIS_READINESS:mcp_timeout'):
                            server.tools()
                            if phase=='tools/call':
                                server.call('mcp__fixture__create',{})
                    finally:
                        server.close()
                    self.assertEqual(received.count(phase),1)
                    if phase=='tools/call':
                        state=bridge.HandoffJournal(journal).load()
                        self.assertEqual(state['operations'][0]['status'],'started')
                    else:
                        self.assertFalse(journal.exists())
            finally:
                release.set();httpd.shutdown();httpd.server_close()


def make_deep_tree(parent, depth, leaf='deep.txt'):
    """Build a directory chain deeper than PATH_MAX-relative helpers allow."""
    import os
    descriptor = os.open(parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        for _ in range(depth):
            os.mkdir('d', dir_fd=descriptor)
            child = os.open('d', os.O_RDONLY | os.O_DIRECTORY, dir_fd=descriptor)
            os.close(descriptor)
            descriptor = child
        handle = os.open(leaf, os.O_WRONLY | os.O_CREAT, 0o600, dir_fd=descriptor)
        os.write(handle, b'SYNTHETIC_DEEP needle\n')
        os.close(handle)
    finally:
        os.close(descriptor)


def remove_tree_iteratively(path):
    # shutil.rmtree recurses per directory level on Python 3.12, and a joined
    # 1500-level path exceeds PATH_MAX on BSD hosts (1024). Lift every nested
    # directory next to the tree and empty it through its own descriptor: no
    # call sees more than one path component, and two descriptors are enough
    # whatever the depth.
    import os
    if not os.path.lexists(path):
        return
    if os.path.islink(path) or not os.path.isdir(path):
        os.unlink(path)
        return
    parent, name = os.path.split(os.path.abspath(path))
    holder = tempfile.mkdtemp(prefix='.remove-', dir=parent)
    os.rename(os.path.join(parent, name), os.path.join(holder, '0'))
    hold = os.open(holder, os.O_RDONLY | os.O_DIRECTORY)
    try:
        pending, lifted = ['0'], 0
        while pending:
            current = pending.pop()
            descriptor = os.open(current, os.O_RDONLY | os.O_DIRECTORY, dir_fd=hold)
            try:
                with os.scandir(descriptor) as entries:
                    children = [(entry.name, entry.is_dir(follow_symlinks=False)) for entry in entries]
                for child, directory in children:
                    if not directory:
                        os.unlink(child, dir_fd=descriptor)
                        continue
                    lifted += 1
                    os.rename(child, str(lifted), src_dir_fd=descriptor, dst_dir_fd=hold)
                    pending.append(str(lifted))
            finally:
                os.close(descriptor)
            os.rmdir(current, dir_fd=hold)
    finally:
        os.close(hold)
    os.rmdir(holder)


PROC = Path('/proc')  # replaced in tests to exercise the hosts that have none


def process_is_zombie(pid):
    """A pidfd calls a dead but unreaped process exited, and ps shows that portably.

    An orphan is normally reaped at once, but a host whose init does not reap
    leaves the zombie behind, where signalling still succeeds.
    """
    import shutil
    if not shutil.which('ps'):
        return False
    state = subprocess.run(['ps', '-o', 'state=', '-p', str(pid)],
                           capture_output=True, text=True, timeout=10).stdout.split()
    return not state or state[0].startswith('Z')


def wait_for_process_exit(pid, timeout):
    """Wait out timeout for pid to exit: a pidfd where there is one, polling elsewhere."""
    import os
    import select
    import time
    deadline = time.monotonic() + timeout
    opener = getattr(os, 'pidfd_open', None)
    if opener is not None:
        try:
            pidfd = opener(pid)
        except ProcessLookupError:
            return True
        except OSError:
            pidfd = None  # pidfds compiled out or refused for this pid
        if pidfd is not None:
            try:
                watcher = select.poll()
                watcher.register(pidfd, select.POLLIN)
                return bool(watcher.poll(max(0.0, deadline - time.monotonic()) * 1000))
            finally:
                os.close(pidfd)
    while True:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        if time.monotonic() >= deadline:
            return process_is_zombie(pid)
        time.sleep(0.02)


def kill_process(pid):
    """SIGKILL a process that may already have gone, and may never have been ours."""
    import os
    import signal
    try:
        os.kill(pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass


def child_process_ids(pid):
    """The children of pid, or None where the host cannot report them.

    /proc answers on Linux kernels built with CONFIG_PROC_CHILDREN; pgrep
    answers everywhere else, including hosts without /proc at all.
    """
    import shutil
    try:
        return [int(value) for value in
                (PROC / str(pid) / 'task' / str(pid) / 'children').read_text().split()]
    except OSError:
        pass
    if not shutil.which('pgrep'):
        return None
    run = subprocess.run(['pgrep', '-P', str(pid)], capture_output=True, text=True, timeout=10)
    if run.returncode not in (0, 1):
        return None
    return [int(value) for value in run.stdout.split()]


class HelperPortabilityTests(unittest.TestCase):
    """#2988: the helpers above must hold where PATH_MAX is 1024 and /proc and pidfds are absent."""

    SPAWN = ("child=subprocess.Popen([sys.executable,'-I','-c',sys.argv[1]],stdin=subprocess.PIPE,"
             'stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL);print(child.pid,flush=True)')

    def test_deep_tree_removal_stays_inside_bsd_path_and_descriptor_limits(self):
        import os
        from unittest.mock import patch
        lengths, live, peak = [], [0], [0]
        def measured(call):
            def wrapper(*arguments, **keywords):
                lengths.extend(len(value) for value in (*arguments, *keywords.values())
                               if isinstance(value, (str, bytes)))
                return call(*arguments, **keywords)
            return wrapper
        def opened(call):
            def wrapper(*arguments, **keywords):
                descriptor = call(*arguments, **keywords)
                live[0] += 1
                peak[0] = max(peak[0], live[0])
                return descriptor
            return wrapper
        def closed(call):
            def wrapper(descriptor):
                live[0] -= 1
                return call(descriptor)
            return wrapper
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / 'workspace'
            root.mkdir()
            (root / 'shallow.txt').write_text('SYNTHETIC_SHALLOW\n')
            make_deep_tree(root, 1500)
            (root / 'd' / 'link').symlink_to(root / 'shallow.txt')
            patches = [patch.object(os, name, measured(getattr(os, name))) for name in
                       ('scandir', 'unlink', 'rmdir', 'rename', 'mkdir', 'stat', 'lstat')]
            patches.append(patch.object(os, 'open', opened(measured(os.open))))
            patches.append(patch.object(os, 'close', closed(os.close)))
            for patcher in patches:
                patcher.start()
            try:
                remove_tree_iteratively(str(root / 'd'))
            finally:
                for patcher in reversed(patches):
                    patcher.stop()
            self.assertEqual(os.listdir(root), ['shallow.txt'])
            self.assertEqual((root / 'shallow.txt').read_text(), 'SYNTHETIC_SHALLOW\n')
        self.assertLessEqual(max(lengths), 1024, 'a cleanup call exceeded the BSD path limit')
        self.assertLessEqual(peak[0], 8, 'cleanup held a descriptor per tree level')

    def orphan(self, seconds):
        """A process this test does not own, so nothing of ours reaps it."""
        run = subprocess.run([sys.executable, '-I', '-c', 'import subprocess,sys;' + self.SPAWN,
                              f'import time;time.sleep({seconds})'],
                             capture_output=True, text=True, timeout=30)
        self.assertEqual(run.returncode, 0, run.stderr)
        pid = int(run.stdout)
        self.addCleanup(kill_process, pid)
        return pid

    def test_process_exit_is_detected_with_and_without_pidfd_support(self):
        import os
        from unittest.mock import patch
        for supported in (True, False):
            replacement = getattr(os, 'pidfd_open', None) if supported else None
            with self.subTest(pidfd=supported), patch.object(os, 'pidfd_open', replacement, create=True):
                pid = self.orphan(1)
                self.assertFalse(wait_for_process_exit(pid, 0.1), 'a running process reported as exited')
                self.assertTrue(wait_for_process_exit(pid, 10), 'exit of a finished process not observed')

    def test_children_are_listed_with_and_without_proc(self):
        from unittest.mock import patch
        parent = subprocess.Popen([sys.executable, '-I', '-c',
                                   'import subprocess,sys;' + self.SPAWN + ';sys.stdin.readline()',
                                   'import sys;sys.stdin.readline()'],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.addCleanup(kill_process, parent.pid)
        try:
            child = int(parent.stdout.readline())
            self.addCleanup(kill_process, child)
            self.assertEqual(child_process_ids(parent.pid), [child])
            with patch.dict(globals(), PROC=Path('/no-proc.invalid')):
                self.assertEqual(child_process_ids(parent.pid), [child])
        finally:
            parent.kill()
            parent.communicate(timeout=10)


class BridgeResilienceTests(unittest.TestCase):
    """#1042: no model or client input may terminate the bridge process."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'workspace'
        self.root.mkdir()
        # Runs before the temporary directory cleanup (cleanups are LIFO).
        self.addCleanup(remove_tree_iteratively, str(self.root / 'd'))
        self.config = {'cwd': str(self.root), 'read_roots': [str(self.root)],
                       'write_roots': [str(self.root)],
                       'allowed_tools': ['Read', 'Write', 'Edit', 'Glob', 'Grep']}
        self.policy = bridge.Policy(self.config)

    def run_bridge(self, lines):
        config = Path(self.temp.name) / 'policy.json'
        config.write_text(json.dumps(self.config))
        config.chmod(0o600)
        run = subprocess.run([sys.executable, '-I', str(SPEC.origin), str(config)],
                             input=b''.join(lines), capture_output=True, timeout=60)
        return run, [json.loads(line) for line in run.stdout.splitlines()]

    @staticmethod
    def line(message):
        return json.dumps(message).encode() + b'\n'

    def test_deep_path_write_is_denied_without_creating_a_junk_tree(self):
        with self.assertRaisesRegex(bridge.Denied, 'depth'):
            self.policy.write('d/' * 1500 + 'f', 'SYNTHETIC')
        self.assertFalse((self.root / 'd').exists())

    def test_path_depth_and_length_caps_apply_to_reads_and_writes(self):
        limit = bridge.MAX_PATH_DEPTH
        self.policy.write('w/' * (limit - 1) + 'f', 'SYNTHETIC_AT_LIMIT')
        self.assertEqual(self.policy.read('w/' * (limit - 1) + 'f'), 'SYNTHETIC_AT_LIMIT')
        with self.assertRaisesRegex(bridge.Denied, 'depth'):
            self.policy.write('w/' * limit + 'f', 'SYNTHETIC_TOO_DEEP')
        self.assertFalse((self.root.joinpath(*['w'] * limit)).exists())
        make_deep_tree(self.root, limit + 4)
        with self.assertRaisesRegex(bridge.Denied, 'depth'):
            self.policy.read('d/' * (limit + 4) + 'deep.txt')
        long_name = '/'.join(['n' * 250] * 20) + '/f'
        for action in (lambda: self.policy.write(long_name, 'SYNTHETIC'),
                       lambda: self.policy.read(long_name)):
            with self.assertRaisesRegex(bridge.Denied, 'length'):
                action()
        self.assertFalse((self.root / ('n' * 250)).exists())

    def test_glob_and_grep_over_an_existing_deep_tree_do_not_crash_dispatch(self):
        (self.root / 'shallow.txt').write_text('SYNTHETIC_SHALLOW needle\n')
        make_deep_tree(self.root, 1500)
        server = bridge.Server(self.policy)
        glob = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Glob', 'arguments': {'pattern': '**/*.txt'}}})
        self.assertFalse(glob.get('isError', False), glob)
        self.assertEqual(json.loads(glob['content'][0]['text']), ['shallow.txt'])
        grep = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Grep', 'arguments': {'pattern': 'needle'}}})
        self.assertFalse(grep.get('isError', False), grep)
        self.assertEqual([hit['path'] for hit in json.loads(grep['content'][0]['text'])], ['shallow.txt'])

    def test_recursion_and_memory_errors_in_a_tool_become_tool_errors(self):
        server = bridge.Server(self.policy)
        for error in (RecursionError, MemoryError):
            def explode(*args, **kwargs):
                raise error('synthetic')
            self.policy.glob = explode
            with self.subTest(error=error.__name__):
                response = server.dispatch({'method': 'tools/call', 'params': {
                    'name': 'Glob', 'arguments': {'pattern': '*'}}})
                self.assertTrue(response['isError'])

    def test_unexpected_failure_is_an_internal_error_not_a_crash(self):
        server = bridge.Server(self.policy)
        def explode(request):
            raise LookupError('SYNTHETIC_PRIVATE_DETAIL')
        server.dispatch = explode
        response = json.loads(bridge.safe_dispatch(server, self.line(
            {'jsonrpc': '2.0', 'id': 3, 'method': 'ping'})))
        self.assertEqual(response['id'], 3)
        self.assertEqual(response['error']['code'], -32603)
        self.assertNotIn('SYNTHETIC_PRIVATE_DETAIL', json.dumps(response))

    def test_stdio_bridge_survives_deep_tree_and_deep_write(self):
        make_deep_tree(self.root, 1500)
        run, replies = self.run_bridge([
            self.line({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                       'params': {'name': 'Glob', 'arguments': {'pattern': '*'}}}),
            self.line({'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call',
                       'params': {'name': 'Write', 'arguments': {'file_path': 'e/' * 1500 + 'f', 'content': 'x'}}}),
            self.line({'jsonrpc': '2.0', 'id': 3, 'method': 'ping'}),
        ])
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        self.assertEqual([reply['id'] for reply in replies], [1, 2, 3])
        self.assertIn('result', replies[0])
        self.assertTrue(replies[1]['result']['isError'])
        self.assertEqual(replies[2]['result'], {})
        self.assertFalse((self.root / 'e').exists())

    def test_malformed_line_is_answered_and_next_request_is_served(self):
        run, replies = self.run_bridge([
            b'{"jsonrpc": "2.0", "id": 1, "method": \n',
            b'\xff\xfe not utf-8\n',
            b'[[[[[[[[[[' * 20000 + b'\n',
            self.line({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'}),
        ])
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        self.assertEqual(len(replies), 4, replies)
        for reply in replies[:3]:
            self.assertEqual(reply, {'jsonrpc': '2.0', 'id': None,
                                     'error': {'code': -32700, 'message': 'Parse error'}})
        self.assertEqual(replies[3], {'jsonrpc': '2.0', 'id': 2, 'result': {}})

    def test_non_object_and_malformed_requests_get_invalid_request(self):
        run, replies = self.run_bridge([
            b'[1, 2]\n', b'5\n', b'"ping"\n', b'null\n',
            self.line({'jsonrpc': '2.0', 'id': 4, 'method': 5}),
            self.line({'jsonrpc': '1.0', 'id': 5, 'method': 'ping'}),
            self.line({'jsonrpc': '2.0', 'id': {'nested': 1}, 'method': 'ping'}),
            self.line({'jsonrpc': '2.0', 'id': True, 'method': 'ping'}),
            # Notifications and client responses are never answered.
            self.line({'jsonrpc': '2.0', 'method': 'tools/call', 'params': {'name': 5}}),
            self.line({'jsonrpc': '2.0', 'id': 6, 'result': {}}),
            self.line({'jsonrpc': '2.0', 'id': 7, 'method': 'ping'}),
        ])
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        invalid = {'code': -32600, 'message': 'Invalid Request'}
        self.assertEqual(replies, [
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': 4, 'error': invalid},
            {'jsonrpc': '2.0', 'id': 5, 'error': invalid},
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': None, 'error': invalid},
            {'jsonrpc': '2.0', 'id': 7, 'result': {}},
        ])

    def test_invalid_tool_call_params_get_invalid_params(self):
        calls = [{'name': 5}, 'Read', {'arguments': {}}, {'name': 'Read', 'arguments': 'note.txt'},
                 {'name': 'Read', 'arguments': None}]
        messages = [self.line({'jsonrpc': '2.0', 'id': index, 'method': 'tools/call', 'params': params})
                    for index, params in enumerate(calls)]
        messages.append(self.line({'jsonrpc': '2.0', 'id': 'after', 'method': 'tools/call'}))
        messages.append(self.line({'jsonrpc': '2.0', 'id': 'served', 'method': 'ping'}))
        run, replies = self.run_bridge(messages)
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        self.assertEqual([reply['id'] for reply in replies], [0, 1, 2, 3, 4, 'after', 'served'])
        for reply in replies[:6]:
            self.assertEqual(reply['error'], {'code': -32602, 'message': 'Invalid params'}, reply)
        self.assertEqual(replies[6]['result'], {})

    def test_oversized_request_lines_are_discarded_and_reading_continues(self):
        import io
        request = b'{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"arguments":{"id":7,"content":"'
        stream = io.BytesIO(request + b'x' * 50 + b'"}}}\n' + b'{"ok": 1}\n' + b'{"id":9,' + b'y' * 60)
        lines = list(bridge.read_request_lines(stream, 64))
        self.assertEqual(len(lines), 3)
        self.assertIsInstance(lines[0], bridge.OversizedRequest)
        self.assertEqual(lines[1], b'{"ok": 1}\n')
        self.assertIsInstance(lines[2], bridge.OversizedRequest)
        # Only an id at the head of a compact request is trusted; never a nested one.
        self.assertEqual(json.loads(bridge.oversized_response(lines[0])),
                         {'jsonrpc': '2.0', 'id': 42, 'error': {'code': -32600, 'message': 'Request exceeds size limit'}})
        self.assertIsNone(json.loads(bridge.oversized_response(lines[2]))['id'])

    def test_oversized_line_with_a_non_json_leading_id_does_not_kill_the_bridge(self):
        # Review repro: leading-zero ids matched the recovery regex, then
        # json.loads(b'01') raised outside the protective try.
        filler = b'x' * (bridge.MAX_REQUEST_BYTES + 1024)
        for head in (b'{"jsonrpc":"2.0","id":01,', b'{"jsonrpc":"2.0","id":-0123,'):
            with self.subTest(head=head):
                run, replies = self.run_bridge([
                    head + b'"method":"ping","params":{"pad":"' + filler + b'"}}\n',
                    self.line({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'}),
                ])
                self.assertEqual(run.returncode, 0, run.stderr[-2000:])
                self.assertEqual(replies, [
                    {'jsonrpc': '2.0', 'id': None, 'error': {'code': -32600, 'message': 'Request exceeds size limit'}},
                    {'jsonrpc': '2.0', 'id': 2, 'result': {}},
                ])

    def test_request_line_cap_fits_a_maximal_write_but_nothing_much_larger(self):
        # The admitted bound: a Write of MAX_FILE_BYTES of text needing two bytes
        # of escaping per byte ('"' and '\\' each become two bytes).
        self.assertLessEqual(bridge.MAX_REQUEST_BYTES, 24 * 1024 * 1024)
        content = '"\\' * (bridge.MAX_FILE_BYTES // 2)
        request = self.line({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {
            'name': 'Write', 'arguments': {'file_path': 'maximal.txt', 'content': content}}})
        self.assertGreater(len(request), 2 * bridge.MAX_FILE_BYTES)
        self.assertLess(len(request), bridge.MAX_REQUEST_BYTES)
        run, replies = self.run_bridge([request, self.line({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'})])
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        self.assertEqual(replies[0]['id'], 1)
        self.assertFalse(replies[0]['result'].get('isError', False), replies[0])
        self.assertEqual((self.root / 'maximal.txt').read_bytes(), content.encode())
        self.assertEqual(replies[1], {'jsonrpc': '2.0', 'id': 2, 'result': {}})

    def test_write_of_dense_control_characters_can_exceed_the_cap_and_is_refused_cleanly(self):
        # JSON escapes each such character as six bytes (), so 4 MiB of
        # them already exceed the 24 MiB line cap: refused before parsing.
        content = '\x01' * (4 * 1024 * 1024)
        request = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {
            'name': 'Write', 'arguments': {'file_path': 'control.txt', 'content': content}}},
            separators=(',', ':')).encode() + b'\n'
        self.assertGreater(len(request), bridge.MAX_REQUEST_BYTES)
        run, replies = self.run_bridge([request, self.line({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'})])
        self.assertEqual(run.returncode, 0, run.stderr[-2000:])
        self.assertEqual(replies, [
            {'jsonrpc': '2.0', 'id': 1, 'error': {'code': -32600, 'message': 'Request exceeds size limit'}},
            {'jsonrpc': '2.0', 'id': 2, 'result': {}},
        ])
        self.assertFalse((self.root / 'control.txt').exists())
        self.assertEqual([path.name for path in self.root.iterdir()], [])

    def test_oversized_id_recovery_accepts_only_json_integers_and_cannot_raise_out(self):
        for head, expected in [(b'{"jsonrpc":"2.0","id":0,', 0), (b'{"jsonrpc":"2.0","id":-7,', -7),
                               (b'{"jsonrpc":"2.0","id":120,', 120), (b'{"jsonrpc":"2.0","id":"a-1",', 'a-1'),
                               (b'{"jsonrpc":"2.0","id":01,', None), (b'{"jsonrpc":"2.0","id":-0123,', None),
                               (b'{"jsonrpc":"2.0","id":00}', None)]:
            with self.subTest(head=head):
                response = json.loads(bridge.oversized_response(bridge.OversizedRequest(head)))
                self.assertEqual(response['id'], expected)
        from unittest.mock import patch
        def broken(request):
            raise ValueError('SYNTHETIC_RECOVERY_BUG')
        with patch.object(bridge, 'oversized_response', broken):
            response = json.loads(bridge.safe_dispatch(bridge.Server(self.policy),
                                                       bridge.OversizedRequest(b'{"jsonrpc":"2.0","id":5,')))
        self.assertEqual(response['error']['code'], -32603)
        self.assertNotIn('SYNTHETIC_RECOVERY_BUG', json.dumps(response))


GREP_PARITY_TREE = {
    'data/numbers.csv': 'id,value\n1,100\n22,2000\n333,30000\n',
    'notes/alpha.md': 'Synthetic Alpha heading\nalpha beta gamma\nTODO: write synthetic tests\n',
    'notes/beta.txt': 'beta\nBETA upper\n  indented beta\n',
    'src/lib.rs': 'pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn sub(a: i32, b: i32) -> i32 { a - b }\n',
    'src/main.rs': 'fn main() {\n    println!("synthetic");\n}\n// TODO(owner): synthetic\n',
}
# Fixed expectations in the regex subset shared by Python re and ripgrep.
GREP_PARITY_TABLE = [
    ('beta', False, [('notes/alpha.md', 2), ('notes/beta.txt', 1), ('notes/beta.txt', 3)]),
    ('beta', True, [('notes/alpha.md', 2), ('notes/beta.txt', 1), ('notes/beta.txt', 2), ('notes/beta.txt', 3)]),
    ('^TODO', False, [('notes/alpha.md', 3)]),
    ('TODO', False, [('notes/alpha.md', 3), ('src/main.rs', 4)]),
    (r'\bfn\s+\w+\(', False, [('src/lib.rs', 1), ('src/lib.rs', 2), ('src/main.rs', 1)]),
    (r'[0-9]{3,}$', False, [('data/numbers.csv', 2), ('data/numbers.csv', 3), ('data/numbers.csv', 4)]),
    ('alpha|gamma', False, [('notes/alpha.md', 2)]),
    ('synthetic', True, [('notes/alpha.md', 1), ('notes/alpha.md', 3), ('src/main.rs', 2), ('src/main.rs', 4)]),
    (r'a \+ b|a - b', False, [('src/lib.rs', 1), ('src/lib.rs', 2)]),
    (r'^\s+\S', False, [('notes/beta.txt', 3), ('src/main.rs', 2)]),
    ('^beta$', False, [('notes/beta.txt', 1)]),
    (r'\d+,\d{4}', False, [('data/numbers.csv', 3), ('data/numbers.csv', 4)]),
]


class PortableGrepTests(unittest.TestCase):
    def test_matcher_starts_and_reports_valid_result(self):
        import os
        data = b'SYNTHETIC_MATCH\n'
        header = json.dumps({'pattern': 'SYNTHETIC_MATCH', 'ignore_case': False, 'limit': 10}).encode() + b'\n'
        result = subprocess.run([sys.executable, '-I', '-S', '-c', bridge.GREP_MATCHER, str(os.getpid())],
            input=header + str(len(data)).encode() + b'\n' + data,
            capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
        self.assertEqual(json.loads(result.stdout)['matches'], [[0, 1, 'SYNTHETIC_MATCH']])

    def test_matcher_respects_lower_inherited_resource_limits(self):
        import os
        launcher = """import os,resource,sys
if sys.platform!='darwin':
    kind=resource.RLIMIT_AS
    soft,hard=resource.getrlimit(kind)
    limit=min([256*1024*1024]+[n for n in (soft,hard) if n!=resource.RLIM_INFINITY])
    resource.setrlimit(kind,(limit,limit))
resource.setrlimit(resource.RLIMIT_CPU,(2,2))
os.execv(sys.executable,[sys.executable,'-I','-S','-c',sys.argv[1],sys.argv[2]])
"""
        data = b'SYNTHETIC_MATCH\n'
        header = json.dumps({'pattern': 'SYNTHETIC_MATCH', 'ignore_case': False, 'limit': 10}).encode() + b'\n'
        result = subprocess.run([sys.executable, '-I', '-S', '-c', launcher, bridge.GREP_MATCHER, str(os.getpid())],
            input=header + str(len(data)).encode() + b'\n' + data,
            capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
        self.assertEqual(json.loads(result.stdout)['matches'], [[0, 1, 'SYNTHETIC_MATCH']])

    # #1823 — the resident-memory monitor exists only on Darwin (Linux uses
    # RLIMIT_AS). Define these tests only there: a skip on Linux would read as
    # an unverified case to the compute acceptance gate, which rejects skips.
    if sys.platform == 'darwin':
        def test_darwin_memory_monitor_refuses_over_budget_matcher(self):
            import os
            code = bridge.GREP_MATCHER.replace('MAX_MATCHER_RESIDENT = 1 << 30', 'MAX_MATCHER_RESIDENT = 1')
            result = subprocess.run([sys.executable, '-I', '-S', '-c', code, str(os.getpid())],
                input=b'', capture_output=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b'check resident memory: MemoryError', result.stderr)

        def test_darwin_memory_monitor_failure_after_startup_stops_matcher(self):
            import os
            for error in ('MemoryError', 'OSError'):
                with self.subTest(error=error):
                    code = bridge.GREP_MATCHER.replace('    def check_memory():',
                        '    memory_checks = 0\n'
                        '    def check_memory():\n'
                        '        global memory_checks\n'
                        '        memory_checks += 1\n'
                        '        if memory_checks == 2: raise ' + error + "('synthetic monitor failure')")
                    child = subprocess.Popen([sys.executable, '-I', '-S', '-c', code, str(os.getpid())],
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        # Keep stdin open: after arming the guardian, the matcher
                        # blocks awaiting input. Only the monitor should stop it.
                        child.wait(timeout=2)
                        self.assertNotEqual(child.returncode, 0)
                        self.assertIn(('check resident memory: ' + error).encode(), child.stderr.read())
                    finally:
                        if child.poll() is None:
                            child.kill()
                        child.communicate(timeout=5)

    def test_matcher_dies_with_parent_during_pathological_regex(self):
        import os
        import select
        import time
        program = r"""import json,os,subprocess,sys
child=subprocess.Popen([sys.executable,'-I','-S','-c',sys.argv[1],str(os.getpid())],
    stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
header=json.dumps({'pattern':'(a+)+$','ignore_case':False,'limit':1000}).encode()+b'\n'
data=b'a'*40+b'b\n'
child.stdin.write(header+str(len(data)).encode()+b'\n'+data);child.stdin.flush()
assert child.stdout.readline()==b'MATCHING\n'
print(child.pid,flush=True)
sys.stdin.readline()
"""
        matcher = bridge.GREP_MATCHER.replace('    for number, line in enumerate(text.splitlines(), 1):',
            "    print('MATCHING', flush=True)\n    for number, line in enumerate(text.splitlines(), 1):")
        parent = subprocess.Popen([sys.executable, '-c', program, matcher],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        pidfd = None
        watcher = None
        try:
            pid = int(parent.stdout.readline())
            if hasattr(os, 'pidfd_open'):
                pidfd = os.pidfd_open(pid)
                watcher = select.poll()
                watcher.register(pidfd, select.POLLIN)
            else:
                watcher = select.kqueue()
                watcher.control([select.kevent(pid, filter=select.KQ_FILTER_PROC,
                    flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT)], 0, 0)
            time.sleep(0.2)
            # It must still be matching, otherwise startup failure would falsely
            # appear to satisfy the parent-death guarantee.
            events = watcher.poll(0) if pidfd is not None else watcher.control([], 1, 0)
            self.assertFalse(events, 'matcher exited before parent-death test')
            parent.communicate('exit\n', timeout=5)
            events = watcher.poll(1000) if pidfd is not None else watcher.control([], 1, 1)
            self.assertTrue(events, 'matcher outlived its parent during regex execution')
        finally:
            if pidfd is not None:
                import signal
                try:
                    signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                os.close(pidfd)
            elif watcher is not None:
                watcher.close()
            if parent.poll() is None:
                parent.kill()
                parent.communicate(timeout=5)

    def test_grep_without_linux_memfd_preserves_results_and_matching_limit(self):
        import os
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            (root / 'note.txt').write_text('SYNTHETIC_MATCH\n')
            policy = bridge.Policy({'cwd': str(root), 'read_roots': [str(root)],
                'write_roots': [], 'allowed_tools': ['Grep']})
            self.addCleanup(policy.close)
            saved = os.__dict__.pop('memfd_create', None)
            try:
                result = policy.grep('SYNTHETIC_MATCH')
                self.assertEqual(len(result), 1)
                self.assertEqual(result[0]['text'], 'SYNTHETIC_MATCH')
                (root / 'bait.txt').write_text('a' * 40 + 'b\n')
                with self.assertRaises(bridge.SearchLimit):
                    policy.grep('(a+)+$')
            finally:
                if saved is not None:
                    os.memfd_create = saved


class BoundedGrepTests(unittest.TestCase):
    """#1038: a model-supplied pattern cannot stall the bridge or its CLI slot."""
    PATHOLOGICAL = '(a+)+$'

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'workspace'
        self.root.mkdir()
        # 40 characters of backtracking bait: exponential for Python's re.
        (self.root / 'bait.txt').write_text('a' * 40 + 'b\n')
        self.config = Path(self.temp.name) / 'policy.json'
        self.config.write_text(json.dumps({'cwd': str(self.root), 'read_roots': [str(self.root)],
                                           'write_roots': [], 'allowed_tools': ['Read', 'Grep']}))
        self.config.chmod(0o600)

    def write_tree(self):
        for relative, content in GREP_PARITY_TREE.items():
            (self.root / relative).parent.mkdir(parents=True, exist_ok=True)
            (self.root / relative).write_text(content)
        (self.root / 'bait.txt').unlink()

    def start_bridge(self, observe_matcher=False):
        import os
        import signal
        args = [sys.executable, '-I', str(SPEC.origin), str(self.config)]
        if observe_matcher:
            observer = Path(__file__).with_name('fixtures') / 'grep_timeout_observer.py'
            args = [sys.executable, '-I', '-c', observer.read_text(), str(SPEC.origin), str(self.config)]
        process = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE if observe_matcher else subprocess.DEVNULL)
        def stop():
            if process.poll() is None:
                process.kill()
            process.wait()
            process.stdin.close()
            process.stdout.close()
            if process.stderr:
                process.stderr.close()
        self.addCleanup(stop)
        self.pending = b''
        return process

    def send(self, process, message):
        process.stdin.write(json.dumps(message).encode() + b'\n')
        process.stdin.flush()

    def receive(self, process, seconds):
        import os
        import select
        import time
        deadline = time.monotonic() + seconds
        while b'\n' not in self.pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([process.stdout], [], [], remaining)[0]:
                return None
            chunk = os.read(process.stdout.fileno(), 65536)
            if not chunk:
                return None
            self.pending += chunk
        line, self.pending = self.pending.split(b'\n', 1)
        return json.loads(line)

    def test_pathological_pattern_is_killed_reaped_and_bridge_keeps_serving(self):
        process = self.start_bridge(observe_matcher=True)
        self.send(process, {'jsonrpc': '2.0', 'id': 1, 'method': 'ping'})
        self.assertEqual(self.receive(process, 10)['id'], 1)
        self.send(process, {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call', 'params': {
            'name': 'Grep', 'arguments': {'pattern': self.PATHOLOGICAL}}})
        self.send(process, {'jsonrpc': '2.0', 'id': 3, 'method': 'ping'})
        # Existing transport watchdog: 5 s leaves 3.5 s beyond the matcher
        # wait for scheduling/startup/reap. Check the exact wait budget below.
        reply = self.receive(process, 5)
        self.assertIsNotNone(reply, 'bridge stalled on a pathological Grep pattern')
        self.assertEqual(reply['id'], 2)
        self.assertTrue(reply['result']['isError'])
        text = reply['result']['content'][0]['text']
        # Advice depends on CPU availability; both outcomes are real timeouts.
        self.assertIn('time limit', text)
        self.assertEqual(self.receive(process, 2), {'jsonrpc': '2.0', 'id': 3, 'result': {}})
        process.stdin.close()
        process.wait(timeout=10)
        audits = [json.loads(line.partition('=')[2]) for line in process.stderr.read().decode().splitlines()
                  if line.startswith('GREP_TIMEOUT_AUDIT=')]
        self.assertEqual(len(audits), 1)
        self.assertEqual(audits[0], [dict(timed_waits=[1.5], expired=True,
                                        killed=True, reaped=True, returncode=-9)])

    def test_parent_death_during_a_long_match_ends_the_bridge_and_its_matcher(self):
        import time
        program = """import json,subprocess,sys
child=subprocess.Popen([sys.executable,'-I',sys.argv[1],sys.argv[2]],stdin=subprocess.PIPE,stdout=subprocess.PIPE,
    stderr=subprocess.DEVNULL)
def send(message):
    child.stdin.write((json.dumps(message)+'\\n').encode()); child.stdin.flush()
send({'jsonrpc':'2.0','id':1,'method':'ping'})
assert json.loads(child.stdout.readline())['id']==1
send({'jsonrpc':'2.0','id':2,'method':'tools/call','params':{'name':'Grep','arguments':{'pattern':sys.argv[3]}}})
print(child.pid,flush=True)
sys.stdin.readline()
"""
        parent = subprocess.Popen([sys.executable, '-c', program, str(SPEC.origin), str(self.config), self.PATHOLOGICAL],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        pid = None
        try:
            pid = int(parent.stdout.readline())
            time.sleep(0.2)
            children = child_process_ids(pid)
            parent.communicate('exit\n', timeout=5)
            self.assertTrue(wait_for_process_exit(pid, 1),
                            'bridge kept running a match after its parent died')
            if children is not None:
                self.assertTrue(children, 'no matcher process was observed during the search')
            deadline = time.monotonic() + 2
            for child in children or []:
                self.assertTrue(wait_for_process_exit(child, max(0.0, deadline - time.monotonic())),
                                'matcher process outlived the bridge')
        finally:
            if pid is not None:
                kill_process(pid)
            if parent.poll() is None:
                parent.kill()
                parent.communicate(timeout=5)

    def test_legitimate_patterns_match_the_fixed_expected_table(self):
        self.write_tree()
        policy = bridge.Policy(json.loads(self.config.read_text()))
        server = bridge.Server(policy)
        for pattern, ignore_case, expected in GREP_PARITY_TABLE:
            with self.subTest(pattern=pattern, ignore_case=ignore_case):
                hits = json.loads(server.call('Grep', {'pattern': pattern, 'ignore_case': ignore_case}))
                self.assertEqual([(hit['path'], hit['line']) for hit in hits], expected)
                for hit in hits:
                    self.assertEqual(hit['text'], GREP_PARITY_TREE[hit['path']].splitlines()[hit['line'] - 1])
        single = json.loads(server.call('Grep', {'pattern': 'beta', 'path': 'notes/beta.txt'}))
        self.assertEqual([(hit['path'], hit['line']) for hit in single], [('beta.txt', 1), ('beta.txt', 3)])
        invalid = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Grep', 'arguments': {'pattern': '(unclosed'}}})
        self.assertTrue(invalid['isError'])

    @unittest.skipUnless(__import__('shutil').which('rg'), 'ripgrep (the Claude Grep engine) is not installed')
    def test_ripgrep_matches_the_same_fixed_table(self):
        self.write_tree()
        for pattern, ignore_case, expected in GREP_PARITY_TABLE:
            with self.subTest(pattern=pattern, ignore_case=ignore_case):
                run = subprocess.run(['rg', '--line-number', '--no-heading', '--with-filename', '--color', 'never',
                                      *(['-i'] if ignore_case else []), '-e', pattern, '.'],
                                     cwd=self.root, capture_output=True, text=True, timeout=30)
                self.assertIn(run.returncode, (0, 1), run.stderr)
                hits = []
                for line in run.stdout.splitlines():
                    path, number, _ = line.split(':', 2)
                    hits.append((path.removeprefix('./'), int(number)))
                self.assertEqual(sorted(hits), expected)

    def grep_with_file_reads_taking(self, seconds_per_file, pattern, **options):
        """Run Grep while every file read advances an injected clock."""
        from unittest.mock import patch
        self.write_tree()
        policy = bridge.Policy(json.loads(self.config.read_text()))
        now = [1000.0]
        read_at = bridge.Policy._read_at
        def slow_read(instance, directory, leaf):
            now[0] += seconds_per_file
            return read_at(instance, directory, leaf)
        with patch.object(bridge, 'SEARCH_CLOCK', lambda: now[0]), \
                patch.object(bridge, 'GREP_READ_SECONDS', 10), \
                patch.object(bridge.Policy, '_read_at', slow_read):
            return bridge.Server(policy).call('Grep', dict(pattern=pattern, **options))

    def test_slow_file_reading_does_not_count_against_the_matching_bound(self):
        # Five files at 1.5 s each: far past the 1.5 s matching bound, inside the read bound.
        result = self.grep_with_file_reads_taking(1.5, 'synthetic', ignore_case=True)
        self.assertIsInstance(result, str, 'a complete search has no truncation note')
        self.assertEqual([(hit['path'], hit['line']) for hit in json.loads(result)],
                         [('notes/alpha.md', 1), ('notes/alpha.md', 3), ('src/main.rs', 2), ('src/main.rs', 4)])

    def test_exhausted_read_budget_returns_partial_results_with_a_path_note(self):
        # 4 s per file against the 10 s read bound: three files are read, then it stops.
        result = self.grep_with_file_reads_taking(4.0, 'synthetic', ignore_case=True)
        self.assertFalse(result.get('isError', False), result)
        hits, note = json.loads(result['content'][0]['text']), result['content'][1]['text']
        self.assertEqual([(hit['path'], hit['line']) for hit in hits],
                         [('notes/alpha.md', 1), ('notes/alpha.md', 3)])
        self.assertIn('partial', note)
        self.assertIn('10 s', note)
        self.assertIn('3 files', note)
        self.assertIn('narrow the path', note)
        self.assertNotIn('pattern', note)

    def test_scan_byte_cap_returns_partial_results_with_a_path_note(self):
        from unittest.mock import patch
        self.write_tree()
        policy = bridge.Policy(json.loads(self.config.read_text()))
        server = bridge.Server(policy)
        total = sum(len(content.encode()) for content in GREP_PARITY_TREE.values())
        with patch.object(bridge, 'MAX_SEARCH_BYTES', total):
            self.assertEqual(len(json.loads(server.call('Grep', {'pattern': 'beta'}))), 3)
        first_two = sum(len(GREP_PARITY_TREE[name].encode()) for name in ('data/numbers.csv', 'notes/alpha.md'))
        with patch.object(bridge, 'MAX_SEARCH_BYTES', first_two):
            result = server.dispatch({'method': 'tools/call', 'params': {
                'name': 'Grep', 'arguments': {'pattern': 'beta'}}})
        self.assertFalse(result.get('isError', False), result)
        self.assertEqual([(hit['path'], hit['line']) for hit in json.loads(result['content'][0]['text'])],
                         [('notes/alpha.md', 2)])
        note = result['content'][1]['text']
        self.assertIn('partial', note)
        self.assertIn('scan limit', note)
        self.assertIn('2 files', note)
        self.assertIn('narrow the path', note)

    def test_match_deadline_kills_and_reaps_before_returning_with_a_controlled_clock(self):
        from types import SimpleNamespace
        from unittest.mock import patch
        now = [100.0]
        events = []
        class Matcher:
            dead = False
            def wait(self, timeout=None):
                events.append(('wait', timeout, now[0]))
                if timeout is not None:
                    now[0] += timeout
                    raise subprocess.TimeoutExpired('matcher', timeout)
                self.dead = True
                return -9
            def kill(self):
                events.append(('kill', now[0]))
            def poll(self):
                return -9 if self.dead else None
        policy = bridge.Policy(json.loads(self.config.read_text()))
        self.addCleanup(policy.close)
        with patch.object(bridge.subprocess, 'Popen', return_value=Matcher()), \
                patch.object(bridge, 'MATCH_CLOCK', lambda: now[0]), \
                patch.object(bridge, 'CHILD_RUSAGE', lambda: SimpleNamespace(ru_utime=0, ru_stime=0)):
            reply = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
                'name': 'Grep', 'arguments': {'pattern': self.PATHOLOGICAL}}})
        self.assertTrue(reply['isError'], reply)
        self.assertIn('time limit', reply['content'][0]['text'])
        self.assertEqual(now[0], 101.5)
        self.assertEqual(events[:3], [('wait', 1.5, 100.0), ('kill', 101.5),
                                  ('wait', None, 101.5)])

    def matching_timeout_text(self, child_cpu_seconds):
        """Force a matching timeout; report `child_cpu_seconds` over 1.5 s of wall clock."""
        from types import SimpleNamespace
        from unittest.mock import patch
        self.write_tree()
        policy = bridge.Policy(json.loads(self.config.read_text()))
        clock = iter([100.0, 101.5])
        usage = iter([SimpleNamespace(ru_utime=4.0, ru_stime=1.0),
                      SimpleNamespace(ru_utime=4.0 + child_cpu_seconds * 0.9, ru_stime=1.0 + child_cpu_seconds * 0.1)])
        # A zero wall bound times out before the (plain literal) matcher can
        # finish, without generating any real CPU load.
        with patch.object(bridge, 'GREP_MATCH_SECONDS', 0), \
                patch.object(bridge, 'MATCH_CLOCK', lambda: next(clock)), \
                patch.object(bridge, 'CHILD_RUSAGE', lambda: next(usage)):
            response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
                'name': 'Grep', 'arguments': {'pattern': 'beta', 'ignore_case': True}}})
        self.assertTrue(response['isError'], response)
        return response['content'][0]['text']

    def test_cpu_bound_matching_timeout_advises_simplifying_the_pattern(self):
        text = self.matching_timeout_text(1.4)
        self.assertIn('time limit', text)
        self.assertIn('simplify the pattern', text)
        self.assertNotIn('busy', text)

    def test_matching_timeout_while_waiting_for_cpu_reports_a_busy_host(self):
        text = self.matching_timeout_text(0.2)
        self.assertIn('time limit', text)
        self.assertIn('busy', text)
        self.assertIn('retry', text)
        self.assertIn('narrow the path', text)
        self.assertNotIn('simplify the pattern', text)

    def test_walk_entry_limit_returns_partial_grep_results_but_still_denies_glob(self):
        from unittest.mock import patch
        self.write_tree()
        policy = bridge.Policy(dict(json.loads(self.config.read_text()), allowed_tools=['Grep', 'Glob']))
        server = bridge.Server(policy)
        # Entries in walk order: data, data/numbers.csv, notes, notes/alpha.md, ...
        with patch.object(bridge, 'MAX_WALK_ENTRIES', 3):
            result = server.call('Grep', {'pattern': '0'})
            with self.assertRaises(bridge.Denied):
                server.call('Glob', {'pattern': '**/*'})
        self.assertEqual([(hit['path'], hit['line']) for hit in json.loads(result['content'][0]['text'])],
                         [('data/numbers.csv', 2), ('data/numbers.csv', 3), ('data/numbers.csv', 4)])
        self.assertIn('entry limit', result['content'][1]['text'])
        self.assertIn('narrow the path', result['content'][1]['text'])


class HelperReadinessTests(unittest.TestCase):
    """#1043 review: the shared verification helper is checked at bridge startup."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'workspace'
        self.root.mkdir()
        (self.root / 'note.txt').write_text('SYNTHETIC_NOTE')

    def serve_from(self, launch, write_roots, with_helper):
        import shutil
        launch.mkdir(parents=True, exist_ok=True)
        shutil.copy(SPEC.origin, launch / 'tool-bridge.py')
        if with_helper:
            shutil.copy(Path(SPEC.origin).with_name('codex-command-sandbox.py'), launch / 'codex-command-sandbox.py')
        config = Path(self.temp.name) / 'policy.json'
        config.write_text(json.dumps({'cwd': str(self.root), 'read_roots': [str(self.root)],
                                      'write_roots': [str(root) for root in write_roots],
                                      'allowed_tools': ['Read', 'Write']}))
        config.chmod(0o600)
        messages = [
            {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {}},
            {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/list'},
            {'jsonrpc': '2.0', 'id': 3, 'method': 'tools/call',
             'params': {'name': 'Read', 'arguments': {'file_path': 'note.txt'}}},
            {'jsonrpc': '2.0', 'id': 4, 'method': 'ping'},
        ]
        run = subprocess.run([sys.executable, '-I', str(launch / 'tool-bridge.py'), str(config)],
                             input=''.join(json.dumps(m) + '\n' for m in messages),
                             capture_output=True, text=True, timeout=30)
        self.assertEqual(run.returncode, 0, run.stderr)
        return run, [json.loads(line) for line in run.stdout.splitlines()]

    def assert_not_ready(self, run, replies):
        self.assertEqual([reply['id'] for reply in replies], [1, 2, 3, 4])
        for reply in replies[:3]:
            self.assertEqual(reply['error']['code'], -32001, reply)
            self.assertIn('JARVIS_READINESS:mcp_start ', reply['error']['message'])
        self.assertEqual(replies[3]['result'], {})
        self.assertIn('verification helper', run.stderr)
        self.assertNotIn('SYNTHETIC_NOTE', run.stdout)

    def test_missing_verification_helper_fails_readiness_instead_of_denying_tools(self):
        run, replies = self.serve_from(Path(self.temp.name) / 'launch', [], with_helper=False)
        self.assert_not_ready(run, replies)

    def test_model_writable_verification_helper_fails_readiness_at_startup(self):
        run, replies = self.serve_from(self.root / 'launch', [self.root], with_helper=True)
        self.assert_not_ready(run, replies)

    def test_packaged_helper_outside_write_roots_is_ready(self):
        run, replies = self.serve_from(Path(self.temp.name) / 'launch', [self.root], with_helper=True)
        self.assertEqual(replies[0]['result']['serverInfo']['name'], 'jarvis-tools')
        self.assertEqual(replies[2]['result']['content'][0]['text'], 'SYNTHETIC_NOTE')

    def test_cached_helper_is_still_refused_for_a_policy_that_can_write_it(self):
        helper_directory = Path(bridge.__file__).resolve().parent
        self.assertIsNotNone(bridge.file_verification())
        with self.assertRaisesRegex(bridge.Denied, 'model-writable'):
            bridge.file_verification([helper_directory])
        policy = bridge.Policy({'cwd': str(helper_directory), 'read_roots': [str(helper_directory)],
                                'write_roots': [str(helper_directory)], 'allowed_tools': ['Read']})
        with self.assertRaises(bridge.Denied):
            policy.read('codex-command-sandbox.py')


class BuildRunnerReadinessTests(unittest.TestCase):
    """#1041: builds never silently fall back to the host runner."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'workspace'
        self.root.mkdir()
        self.scratch=Path(self.temp.name)/'scratch';self.scratch.mkdir(mode=0o700)
        self.fakebin = Path(self.temp.name) / 'bin'
        self.fakebin.mkdir()
        for name in ('cargo', 'npm', 'npx', 'printf'):
            tool = self.fakebin / name
            tool.write_text('#!/bin/sh\necho SYNTHETIC_HOST_RUN\n')
            tool.chmod(0o700)

    def policy(self, **extra):
        config = {'cwd': str(self.root), 'read_roots': [str(self.root)],
                  'write_roots': [str(self.root)],
                  'allowed_tools': ['Bash(cargo *)', 'Bash(npm *)', 'Bash(npx *)', 'Bash(printf *)'],
                  'environment': {'PATH': str(self.fakebin) + ':/usr/bin'},
                  'build_scratch_dir':str(self.scratch)}
        config.update(extra)
        return bridge.Policy(config)

    def test_missing_vm_config_fails_closed_for_every_build_command(self):
        for runner in ({}, {'build_runner': 'unavailable'}, {'build_runner': 'vm'}):
            policy = self.policy(**runner)
            self.assertIsNone(policy.build_runner)
            for command in ('cargo test', 'npm test', 'npx tsc'):
                with self.subTest(runner=runner, command=command):
                    with self.assertRaises(bridge.Readiness) as raised:
                        policy.run_command(command)
                    self.assertIn('JARVIS_READINESS:build_vm_unavailable', str(raised.exception))
                    self.assertIn('AUGMENTAGENT_BUILD_VM=host', str(raised.exception))

    def test_readiness_reaches_the_model_as_a_named_tool_error(self):
        server = bridge.Server(self.policy())
        response = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo build'}}})
        self.assertTrue(response['isError'])
        self.assertIn('JARVIS_READINESS:build_vm_unavailable', response['content'][0]['text'])

    def test_runner_selection_is_explicit(self):
        self.assertEqual(self.policy(build_runner='host').build_runner, 'host')
        config = Path(self.temp.name) / 'runtime.json'
        self.assertEqual(self.policy(build_vm_config=str(config)).build_runner, 'vm')
        with self.assertRaises(bridge.Denied):
            self.policy(build_runner='container')

    @requires_sandbox
    def test_non_build_commands_are_unaffected_by_a_missing_vm(self):
        outcome = self.policy().run_command('printf synthetic')
        self.assertEqual(outcome['exit_code'], 0, outcome)
        # Non-build commands always run in the host command sandbox.
        self.assertEqual(list(outcome)[0], 'runner')
        self.assertEqual(outcome['runner'], 'host')

    @requires_sandbox
    def test_host_opt_out_runs_builds_on_the_host_and_names_the_runner(self):
        outcome = self.policy(build_runner='host').run_command('cargo test')
        self.assertEqual(outcome['exit_code'], 0, outcome)
        self.assertIn('SYNTHETIC_HOST_RUN', outcome['stdout'])
        self.assertEqual(outcome['runner'], 'host')
        # First key, so a truncated serialisation still names the runner.
        self.assertTrue(json.dumps(outcome).startswith('{"runner": "host"'))

    @requires_sandbox
    def test_host_build_fixture_writes_but_cannot_read_credentials_or_network(self):
        private = Path(self.temp.name) / 'synthetic-credentials.json'
        private.write_text('SYNTHETIC_PRIVATE')
        cargo = self.fakebin / 'cargo'
        cargo.write_text('#!/usr/bin/python3 -I\nimport json,socket,pathlib\n'
            'result={}\n'
            'for key, operation in [("credentials", lambda: pathlib.Path(' + repr(str(private)) + ').read_text()),'
            '("network", lambda: socket.socket().connect(("127.0.0.1", 1)))]:\n'
            ' try: operation(); result[key]="allowed"\n'
            ' except PermissionError: result[key]="denied"\n'
            'pathlib.Path("fixture-built.txt").write_text("synthetic built result")\n'
            'result["build_write"]=pathlib.Path("fixture-built.txt").read_text()\n'
            'print(json.dumps(result))\n')
        outcome = self.policy(build_runner='host').run_command('cargo test')
        self.assertEqual(outcome['exit_code'], 0, outcome)
        self.assertEqual(json.loads(outcome['stdout']), {'credentials': 'denied', 'network': 'denied', 'build_write': 'synthetic built result'})
        self.assertFalse((self.root / 'fixture-built.txt').exists(), 'build artifacts remain inside isolated build output')

    def test_vm_runner_outcome_names_the_runner(self):
        policy = self.policy(build_vm_config=str(Path(self.temp.name) / 'runtime.json'))
        policy.run_vm_build = lambda argv, timeout: {'exit_code': 0, 'stdout': '', 'stderr': ''}
        outcome = policy.run_command('cargo test')
        self.assertEqual(outcome['runner'], 'vm')
        self.assertEqual(list(outcome)[0], 'runner')

    def call_bash(self, policy, command, timeout=120):
        return bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': command, 'timeout': timeout}}})

    def test_quoted_build_command_is_gated_and_names_the_runner(self):
        policy = self.policy(build_vm_config=str(Path(self.temp.name) / 'runtime.json'))
        policy.run_vm_build = lambda argv, timeout: {'exit_code': 0, 'stdout': '', 'stderr': ''}
        response = self.call_bash(policy, '"cargo" test')
        self.assertTrue(response['content'][0]['text'].startswith('{"runner": "vm"'), response)

    def test_vm_denial_after_the_build_started_keeps_the_runner(self):
        policy = self.policy(build_vm_config=str(Path(self.temp.name) / 'runtime.json'))
        def broker_fails_mid_build(argv, timeout):
            policy.mark_command_started()
            raise bridge.Denied('VM execution or cleanup failed')
        policy.run_vm_build = broker_fails_mid_build
        response = self.call_bash(policy, 'cargo test')
        self.assertTrue(response['isError'])
        self.assertTrue(response['content'][0]['text'].startswith('[runner=vm] '), response)

    def test_refusal_before_any_process_starts_carries_no_runner(self):
        policy = self.policy(build_runner='host', environment={'PATH': str(Path(self.temp.name) / 'empty')})
        response = self.call_bash(policy, 'cargo test')
        self.assertTrue(response['isError'])
        self.assertNotIn('[runner=', response['content'][0]['text'])
        policy = self.policy(build_vm_config=str(Path(self.temp.name) / 'runtime.json'))
        policy.run_vm_build = lambda argv, timeout: (_ for _ in ()).throw(bridge.Denied('VM runtime is unavailable'))
        self.assertNotIn('[runner=', self.call_bash(policy, 'cargo test')['content'][0]['text'])

    @requires_sandbox
    def test_host_build_timeout_after_start_keeps_the_runner(self):
        slow = self.fakebin / 'cargo'
        slow.write_text('#!/bin/sh\nexec sleep 30\n')
        response = self.call_bash(self.policy(build_runner='host'), 'cargo test', timeout=1)
        self.assertTrue(response['isError'])
        self.assertTrue(response['content'][0]['text'].startswith('[runner=host] '), response)


class AbandonedCleanupHoldTests(unittest.TestCase):
    """#2799: a hold left by a bridge that died mid-command must not wedge builds.

    The reasoner watchdog kills the whole provider tree, so the VM supervisor can
    die before writing its receipt. The session keeps an `inflight` marker for a
    dead owner, and every later readiness check failed with CleanupUnverified.
    These scenarios fake the /proc observations so they run on any host.
    """

    def setUp(self):
        import os
        from unittest.mock import patch
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.scratch_root = Path(self.temp.name) / 'scratch'
        self.scratch_root.mkdir(mode=0o700)
        self.gone = True
        self.in_use = False
        self.own_namespace = True
        self.live_start = None
        for name, value in [('process_gone', lambda pid, start: self.gone),
                            ('session_in_use', lambda path: self.in_use),
                            ('proc_is_own_namespace', lambda: self.own_namespace),
                            ('process_start_time', lambda pid: self.live_start)]:
            patcher = patch.object(bridge, name, side_effect=value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def abandoned_session(self, phase='inflight', receipt=None):
        import os
        session = self.scratch_root / 'jarvis-vm-session-abandoned'
        session.mkdir(mode=0o700)
        owner = session / 'owner.json'
        owner.write_text(json.dumps({'pid': 954113, 'start_time': '803869757'})); owner.chmod(0o600)
        image = session / 'build-cache.img'; image.write_bytes(b''); image.chmod(0o600)
        build = session / 'tmp' / 'jarvis-vm-build-gtvi3nz4'
        build.mkdir(parents=True, mode=0o700); (session / 'tmp').chmod(0o700)
        (build / 'workspace').mkdir()
        if receipt is not None:
            (build / 'cleanup-complete').write_bytes(receipt); (build / 'cleanup-complete').chmod(0o600)
        marker = session / 'cleanup-pending'
        marker.write_text(json.dumps({'version': 1, 'phase': phase,
                                      'receipt': 'tmp/jarvis-vm-build-gtvi3nz4/cleanup-complete'}))
        marker.chmod(0o600)
        return session

    def scratch(self):
        scratch = bridge.BuildScratch(str(self.scratch_root))
        scratch.cache_bytes = 64 * 1024**2
        scratch.statvfs = BuildScratchTests.fake_statvfs(free_bytes=500 * 1024**3)
        return scratch

    def test_dead_owner_without_receipt_is_reclaimed_before_readiness(self):
        for phase in ('inflight', 'unverified'):
            with self.subTest(phase=phase):
                session = self.abandoned_session(phase)
                report = self.scratch().preflight()
                self.assertTrue(report['ready'])
                self.assertFalse(session.exists(), 'abandoned hold still blocks every later build')

    def test_admission_reclaims_an_abandoned_hold(self):
        session = self.abandoned_session()
        self.scratch().check_cleanup()
        self.assertFalse(session.exists())

    def test_surviving_vm_process_keeps_the_hold(self):
        session = self.abandoned_session()
        self.in_use = True
        with self.assertRaises(bridge.CleanupUnverified):
            self.scratch().preflight()
        with self.assertRaises(bridge.CleanupUnverified):
            self.scratch().check_cleanup()
        self.assertTrue((session / 'cleanup-pending').exists(), 'a live VM\'s storage was released')
        self.assertTrue((session / 'tmp/jarvis-vm-build-gtvi3nz4/workspace').is_dir())

    def test_owner_not_proven_gone_keeps_the_hold(self):
        session = self.abandoned_session('unverified')
        self.gone = False
        with self.assertRaises(bridge.CleanupUnverified):
            self.scratch().check_cleanup()
        self.assertTrue((session / 'cleanup-pending').exists())

    def test_live_inflight_owner_is_still_busy(self):
        session = self.abandoned_session()
        self.gone = False
        self.live_start = '803869757'
        with self.assertRaises(bridge.Readiness) as raised:
            self.scratch().preflight()
        self.assertEqual(raised.exception.category, 'build_storage_busy')
        self.assertTrue((session / 'cleanup-pending').exists())

    def test_foreign_proc_namespace_never_reclaims(self):
        session = self.abandoned_session()
        self.own_namespace = False
        with self.assertRaises(bridge.CleanupUnverified):
            self.scratch().check_cleanup()
        self.assertTrue(session.exists())

    def test_unreadable_owner_record_keeps_the_hold(self):
        session = self.abandoned_session()
        (session / 'owner.json').write_text('{"pid": "954113"}')
        with self.assertRaises(bridge.CleanupUnverified):
            self.scratch().check_cleanup()
        self.assertTrue(session.exists())


@unittest.skipUnless(sys.platform.startswith('linux'), 'reads /proc')
class AbandonedCleanupProcTests(unittest.TestCase):
    """#2799: the /proc observations behind reclamation, against real processes."""

    def test_reaped_process_is_gone_and_reused_identity_is_gone(self):
        import os
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
        start = bridge.process_start_time(child.pid)
        self.assertFalse(bridge.process_gone(child.pid, start))
        self.assertTrue(bridge.process_gone(child.pid, str(int(start) + 1)), 'a reused pid is a different process')
        child.kill(); child.wait()
        self.assertTrue(bridge.process_gone(child.pid, start))
        self.assertTrue(bridge.proc_is_own_namespace())

    def test_process_with_cwd_args_or_fd_in_session_is_in_use(self):
        import os
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary) / 'jarvis-vm-session-x'; session.mkdir()
            image = session / 'build-cache.img'; image.write_bytes(b'')
            self.assertFalse(bridge.session_in_use(session))
            for kwargs in [{'args': [sys.executable, '-c', 'import time; time.sleep(30)'], 'cwd': session},
                           {'args': [sys.executable, '-c', 'import time,sys; time.sleep(30)', f'file={image}']},
                           {'args': [sys.executable, '-c', f'import time; f=open({str(image)!r}); time.sleep(30)']}]:
                with self.subTest(kwargs=kwargs):
                    child = subprocess.Popen(**kwargs)
                    try:
                        deadline = __import__('time').monotonic() + 5
                        while not bridge.session_in_use(session):
                            self.assertLess(__import__('time').monotonic(), deadline, 'process holding the session not seen')
                            __import__('time').sleep(0.02)
                    finally:
                        child.kill(); child.wait()
            sibling = Path(temporary) / 'jarvis-vm-session-xy'; sibling.mkdir()
            child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], cwd=sibling)
            try:
                __import__('time').sleep(0.2)
                self.assertFalse(bridge.session_in_use(session), 'a sibling session prefix is not this session')
            finally:
                child.kill(); child.wait()

    def test_only_an_argument_at_or_beneath_the_session_holds_it(self):
        """#2803: a qemu option naming a lookalike path elsewhere is not this session."""
        import time
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary) / 'jarvis-vm-session-x'; session.mkdir()
            lookalike = Path(temporary) / 'mirror' / str(session).lstrip('/')
            lookalike.mkdir(parents=True)
            for holder, expected in [(lookalike, False), (session, True)]:
                option = f'if=none,format=raw,file={holder}/build-cache.img'
                with self.subTest(holder=str(holder)):
                    child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)', option])
                    try:
                        deadline = time.monotonic() + 5
                        while option not in Path(f'/proc/{child.pid}/cmdline').read_bytes().decode():
                            self.assertLess(time.monotonic(), deadline, 'the child never reached its arguments')
                            time.sleep(0.02)
                        self.assertEqual(bridge.session_in_use(session), expected, option)
                    finally:
                        child.kill(); child.wait()

    def test_a_process_whose_entry_denies_inspection_holds_no_session(self):
        """#2803: /proc denies the descriptors of a process this bridge never started."""
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary) / 'jarvis-vm-session-x'; session.mkdir(mode=0o700)
            child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
            listdir = bridge.os.listdir
            def denied(path):
                if path == '/proc':
                    return [str(child.pid)]
                if path.endswith('/fd'):
                    raise PermissionError(13, 'Permission denied')
                return listdir(path)
            try:
                with patch.object(bridge.os, 'listdir', side_effect=denied):
                    self.assertFalse(bridge.session_in_use(session),
                                     'an unrelated process no one can inspect wedged every later build')
            finally:
                child.kill(); child.wait()


@unittest.skipUnless(sys.platform == 'linux', 'build VM is Linux-only; refused off Linux (#2753)')
class BuildCacheDirectoryTests(unittest.TestCase):
    """gVisor (spec D10): a per-session cache directory with the same budgets as the image."""

    def setUp(self):
        import os
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(os.path.realpath(temporary.name)) / 'scratch'; self.root.mkdir(mode=0o700)

    def session(self):
        import os
        from unittest.mock import patch
        scratch = bridge.BuildScratch(str(self.root))
        scratch.directory_mode = True
        scratch.cache_bytes = 1024**2
        scratch.statvfs = lambda target: os.statvfs_result((4096, 4096, 0, 0, 500 * 1024**3 // 4096, 0, 0, 0, 0, 255))
        with patch.object(bridge.subprocess, 'run', side_effect=AssertionError('mke2fs ran for a directory cache')):
            scratch.open()
        self.addCleanup(scratch.close)
        self.assertTrue(scratch.cache.is_dir() and not (scratch.session / scratch.IMAGE_NAME).exists())
        return scratch

    def assertOverBudget(self, scratch):
        with self.assertRaises(bridge.Readiness) as raised:
            scratch.check_cache_budget()
        self.assertEqual(raised.exception.category, 'build_cache_full')

    def test_walk_bounds_count_as_over_budget(self):
        import os
        scratch = self.session()
        outside = self.root.parent / 'outside.bin'; outside.write_bytes(b'x' * (4 * 1024**2))
        (scratch.cache / 'link').symlink_to(outside)
        (scratch.cache / 'target').mkdir(); (scratch.cache / 'target/small').write_bytes(b'x' * 4096)
        scratch.check_cache_budget()  # a symlink to a big file is not followed
        scratch.WALK_ENTRIES = 2
        self.assertOverBudget(scratch)  # the entry bound alone
        scratch.WALK_ENTRIES = bridge.BuildScratch.WALK_ENTRIES
        scratch.WALK_SECONDS = -1
        self.assertOverBudget(scratch)  # the time bound alone
        scratch.WALK_SECONDS = bridge.BuildScratch.WALK_SECONDS
        (scratch.cache / 'target/big').write_bytes(os.urandom(2 * 1024**2))
        self.assertOverBudget(scratch)  # real bytes over the cap

    def test_over_budget_resets_only_own_session(self):
        import os, stat as stat_module
        mine, other = self.session(), self.session()
        (other.cache / 'kept').write_bytes(b'x' * 4096); (other.cache / 'kept').chmod(0o640)
        (mine.cache / 'small').write_bytes(b'x' * 4096); (mine.cache / 'small').chmod(0o640)
        self.assertFalse(mine.reset_cache_if_over_budget())
        self.assertEqual(stat_module.S_IMODE((mine.cache / 'small').stat().st_mode), 0o640, 'the cache was chmodded')
        (mine.cache / 'deep').mkdir(); (mine.cache / 'deep/big').write_bytes(os.urandom(2 * 1024**2))
        self.assertTrue(mine.reset_cache_if_over_budget())
        self.assertEqual(list(mine.cache.iterdir()), [])
        self.assertEqual(stat_module.S_IMODE(mine.cache.stat().st_mode), 0o700)
        self.assertEqual((other.cache / 'kept').read_bytes(), b'x' * 4096)
        self.assertEqual(stat_module.S_IMODE((other.cache / 'kept').stat().st_mode), 0o640)
        # Admission counts each directory cache's last walked usage, like an image's allocated blocks.
        third = bridge.BuildScratch(str(self.root)); third.directory_mode = True
        third.cache_bytes, third.budget_bytes, third.statvfs = mine.cache_bytes, mine.cache_bytes + 2048, mine.statvfs
        other.check_cache_budget()
        self.assertGreaterEqual(int((other.session / other.USAGE_NAME).read_text()), 4096)
        with self.assertRaises(bridge.Readiness) as raised:
            third.open()
        self.assertEqual(raised.exception.category, 'build_scratch_space')


class BuildScratchTests(unittest.TestCase):
    """#1036: VM build scratch lives under the configured root, never /tmp."""

    def setUp(self):
        import os
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        base = Path(self.temp.name)
        self.root = base / 'workspace'; self.root.mkdir()
        (self.root / 'Cargo.toml').write_text('[package]\nname="synthetic"\n')
        self.scratch = base / 'scratch'; self.scratch.mkdir(mode=0o700)
        # Anything that falls back to the default temp dir lands here.
        self.default_tmp = base / 'default-tmp'; self.default_tmp.mkdir()
        original = tempfile.tempdir
        tempfile.tempdir = str(self.default_tmp)
        self.addCleanup(setattr, tempfile, 'tempdir', original)
        self.registry = base / 'operator-registry'
        (self.registry / 'cache/index.crates.io-synthetic').mkdir(parents=True)
        (self.registry / 'index/index.crates.io-synthetic').mkdir(parents=True)
        (self.registry / 'cache/index.crates.io-synthetic/synthetic-1.0.0.crate').write_bytes(b'x' * 64)
        (self.registry / 'src').mkdir()
        (self.registry / 'src/extracted.rs').write_text('not copied')
        artifact = base / 'runtime-artifact'; artifact.write_text('synthetic')
        self.runtime_config = {key: str(artifact) for key in ('qemu', 'kernel', 'busybox', 'firmware',
                               'data_dir', 'library_dir', 'module_dir')}
        self.runtime_config.update(modules=[str(artifact)], memory_mb=512, registry=str(self.registry))
        self.calls = []
        test = self

        class FakeVm:
            class Unavailable(ValueError):
                pass

            class CommandTimedOut(Unavailable):
                pass

            class ExecutionFailed(Unavailable):
                pass

            class CleanupUnverified(Unavailable):
                pass

            class Runtime:
                @staticmethod
                def load(path):
                    runtime = FakeVm.Runtime(); runtime.config = test.runtime_config
                    return runtime

            @staticmethod
            def run(runtime, workspace, argv, environment, timeout=120, node_workspaces=(),
                    download_info=None, scratch_dir=None, build_cache=None, storage_lease=None, cleanup_receipt=None,
                    failure_evidence=None):
                test.calls.append({'workspace': Path(workspace), 'argv': argv, 'environment': environment,
                                   'timeout': timeout, 'scratch_dir': scratch_dir, 'build_cache': build_cache,
                                   'failure_evidence': failure_evidence})
                return {'exit_code': 0, 'stdout': '', 'stderr': ''}
        self.fake_vm = FakeVm

    def policy(self, **extra):
        config = {'cwd': str(self.root), 'read_roots': [str(self.root)], 'write_roots': [str(self.root)],
                  'allowed_tools': ['Read', 'Write', 'Bash(cargo *)', 'Bash(printf *)'],
                  'build_vm_config': str(Path(self.temp.name) / 'runtime.json'),
                  'build_scratch_dir': str(self.scratch), 'build_timeout_secs': 600}
        config.update(extra)
        policy = bridge.Policy(config)
        policy._vm_helper = lambda: self.fake_vm
        policy._scratch.cache_bytes = 64 * 1024**2  # keep the synthetic image small
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=500 * 1024**3)
        self.addCleanup(policy.close)
        return policy

    @staticmethod
    def fake_statvfs(free_bytes):
        import os
        def statvfs(target):
            return os.statvfs_result((4096, 4096, 0, 0, free_bytes // 4096, 0, 0, 0, 0, 255))
        return statvfs

    def under(self, path, root):
        return Path(path).resolve().is_relative_to(Path(root).resolve())

    @requires_build_cache
    def test_snapshot_control_and_cache_paths_resolve_under_the_scratch_root(self):
        policy = self.policy()
        policy.run_command('cargo build')
        call = self.calls[0]
        self.assertTrue(self.under(call['workspace'], self.scratch), call)
        self.assertTrue(self.under(call['scratch_dir'], self.scratch), call)
        self.assertTrue(self.under(call['build_cache'], self.scratch), call)
        self.assertNotIn('CARGO_HOME', call['environment'], 'the guest points Cargo at the build cache')
        self.assertEqual(list(self.default_tmp.iterdir()), [], 'nothing may use the default temp dir')

    def test_missing_or_unsafe_scratch_root_fails_closed_naming_the_path(self):
        import os
        missing = Path(self.temp.name) / 'absent-scratch'
        policy = self.policy(build_scratch_dir=str(missing))
        with self.assertRaises(bridge.Readiness) as raised:
            policy.run_command('cargo build')
        self.assertIn('JARVIS_READINESS:build_scratch_unavailable', str(raised.exception))
        self.assertIn(str(missing), str(raised.exception))
        self.assertEqual(self.calls, [], 'no build may run without scratch')
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo build'}}})
        self.assertTrue(response['content'][0]['text'].startswith('JARVIS_READINESS:build_scratch_unavailable'))
        for mode in (0o777, 0o755, 0o750, 0o500):
            self.scratch.chmod(mode)
            with self.subTest(mode=oct(mode)), self.assertRaises(bridge.Readiness):
                self.policy().run_command('cargo build')
        self.scratch.chmod(0o700)
        link = Path(self.temp.name) / 'scratch-link'; link.symlink_to(self.scratch)
        with self.assertRaises(bridge.Readiness):
            self.policy(build_scratch_dir=str(link)).run_command('cargo build')
        with self.assertRaises(bridge.Readiness):
            self.policy(build_scratch_dir=None).run_command('cargo build')
        self.assertEqual(self.calls, [])

    def test_scratch_root_inside_a_write_root_makes_only_builds_unavailable(self):
        inside = self.root / 'scratch'; inside.mkdir(mode=0o700)
        (self.root / 'note.md').write_text('synthetic')
        for scratch in (str(inside), 'relative/scratch'):
            policy = self.policy(build_scratch_dir=scratch)  # the bridge still starts
            self.assertEqual(policy.read('note.md'), 'synthetic')
            with self.subTest(scratch=scratch), self.assertRaises(bridge.Readiness) as raised:
                policy.run_command('cargo build')
            self.assertIn('JARVIS_READINESS:build_scratch_unavailable', str(raised.exception))
        self.assertEqual(list(inside.iterdir()), [])
        self.assertEqual(self.calls, [])

    @requires_build_cache
    def test_low_free_space_is_refused_before_any_file_is_created(self):
        policy = self.policy()
        policy._scratch.cache_bytes = 12 * 1024**3
        policy._scratch.headroom_bytes = 20 * 1024**3
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=31 * 1024**3)
        with self.assertRaises(bridge.Readiness) as raised:
            policy.run_command('cargo build')
        self.assertIn('JARVIS_READINESS:build_scratch_space', str(raised.exception))
        self.assertIn(str(self.scratch), str(raised.exception))
        self.assertEqual(list(self.scratch.iterdir()), [], 'nothing is created when space is short')
        self.assertEqual(self.calls, [])
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=32 * 1024**3)
        policy._scratch.cache_bytes = 64 * 1024**2
        policy.run_command('cargo build')
        self.assertEqual(len(self.calls), 1)

    def test_preflight_accounts_for_shared_reserve_after_cache_without_allocating(self):
        gib = 1024**3
        policy = self.policy(command_storage={
            'lock': str(Path(self.temp.name) / 'disk-build.lock'),
            'floor_bytes': 15*gib, 'admission_bytes': 25*gib})
        policy._scratch.cache_bytes = 12*gib
        policy._scratch.headroom_bytes = 20*gib
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=36*gib)
        with self.assertRaises(bridge.Readiness) as raised:
            policy.preflight_builds()
        self.assertEqual(raised.exception.category, 'build_storage_reserve')
        with self.assertRaises(bridge.Readiness) as actual:
            policy.run_command('cargo build')
        self.assertEqual(actual.exception.category, raised.exception.category)
        reply = bridge.Server(policy).dispatch({'method': 'tools/call',
            'params': {'name': 'Bash', 'arguments': {'command': 'cargo build'}}})
        self.assertTrue(reply['isError'])
        evidence = json.loads(reply['content'][1]['text'].split(':', 1)[1])
        self.assertEqual(evidence, {'category': 'build_storage_reserve',
            'available_bytes': 36*gib, 'required_bytes': 37*gib})
        self.assertIsNone(policy._scratch.session)
        self.assertEqual(list(self.scratch.iterdir()), [])
        self.assertEqual(self.calls, [])
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=37*gib)
        report = policy.preflight_builds()
        self.assertTrue(report['ready'])
        self.assertEqual(report['required_bytes'], 37*gib)
        self.assertIsNone(policy._scratch.session)
        self.assertEqual(list(self.scratch.iterdir()), [])
        self.assertEqual(self.calls, [])

    def test_preflight_observes_busy_shared_lease_without_creating_lock_files(self):
        config = {'lock': str(Path(self.temp.name) / 'disk-build.lock'),
                  'floor_bytes': 0, 'admission_bytes': 0}
        policy = self.policy(command_storage=config)
        before = set(Path(self.temp.name).iterdir())
        policy.preflight_builds()
        self.assertEqual(set(Path(self.temp.name).iterdir()), before)
        with bridge.CommandStorage(config, self.scratch):
            with self.assertRaises(bridge.Readiness) as raised:
                policy.preflight_builds()
            self.assertEqual(raised.exception.category, 'build_storage_busy')
        self.assertTrue(policy.preflight_builds()['ready'])
        self.assertIsNone(policy._scratch.session)
        self.assertEqual(self.calls, [])

    def test_preflight_preserves_read_only_profiles_with_no_build_requirements(self):
        policy = self.policy(allowed_tools=['Read'], build_scratch_dir=None)
        self.assertEqual(policy.preflight_builds(), {'ready': True, 'builds_required': False})
        self.assertEqual(self.calls, [])

    @requires_build_cache
    def test_admission_holds_an_exclusive_lock_on_the_scratch_root(self):
        import fcntl, os
        policy = self.policy()
        observed = []
        original = policy._scratch._require_space
        def probe(root_fd):
            other = os.open(self.scratch, os.O_RDONLY | os.O_DIRECTORY)
            try:
                fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
                observed.append('unlocked')
            except BlockingIOError:
                observed.append('locked')
            finally:
                os.close(other)
            return original(root_fd)
        policy._scratch._require_space = probe
        policy.run_command('cargo build')
        self.assertEqual(observed, ['locked'], 'space check and session creation must be one critical section')
        other = os.open(self.scratch, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)  # released afterwards
        finally:
            os.close(other)

    def test_retained_compute_reservations_share_build_capacity_and_fail_closed(self):
        import os
        policy = self.policy()
        storage = self.scratch / 'compute-artifacts'
        storage.mkdir(mode=0o700)
        ledger = storage / 'usage.json'
        reserved = 640 * 1024**2
        ledger.write_text(json.dumps({'schemaVersion': 1, 'reservedBytes': reserved}))
        ledger.chmod(0o600)
        root_fd = policy._scratch._open_root()
        self.addCleanup(os.close, root_fd)
        cap = policy._scratch.cache_bytes
        policy._scratch.budget_bytes = cap + reserved - 1
        with self.assertRaises(bridge.Readiness, msg='artifact reservations must count against the build budget'):
            policy._scratch._require_space(root_fd)
        policy._scratch.budget_bytes = cap + reserved
        policy._scratch.statvfs = self.fake_statvfs(policy._scratch.headroom_bytes + cap + reserved - 4096)
        with self.assertRaises(bridge.Readiness, msg='future artifact growth must reserve free disk capacity'):
            policy._scratch._require_space(root_fd)
        policy._scratch.statvfs = self.fake_statvfs(policy._scratch.headroom_bytes + cap + reserved)
        policy._scratch._require_space(root_fd)
        ledger.write_text('{invalid')
        with self.assertRaises(bridge.Readiness, msg='invalid accounting cannot silently become zero'):
            policy._scratch._require_space(root_fd)

    @requires_build_cache
    def test_concurrent_sessions_share_one_budget_and_reserve_unallocated_growth(self):
        import os
        cap = 64 * 1024**2
        first = self.policy()
        first.run_command('cargo build')
        image = first._scratch.cache
        with open(image, 'r+b') as handle:  # the first session's build wrote 8 MiB
            handle.seek(1024**2); handle.write(os.urandom(8 * 1024**2))
        allocated = os.stat(image).st_blocks * 512
        second = self.policy()
        second._scratch.headroom_bytes = 0
        # Budget: allocated blocks of existing images plus the new cap.
        second._scratch.budget_bytes = allocated + cap - 1
        with self.assertRaises(bridge.Readiness) as raised:
            second.run_command('cargo build')
        self.assertIn('build_scratch_space', str(raised.exception))
        second._scratch.budget_bytes = allocated + cap
        # Free space must also cover the first image's unallocated growth.
        second._scratch.statvfs = self.fake_statvfs(free_bytes=(cap - allocated) + cap - 4096)
        with self.assertRaises(bridge.Readiness):
            second.run_command('cargo build')
        second._scratch.statvfs = self.fake_statvfs(free_bytes=(cap - allocated) + cap + 4096)
        second.run_command('cargo build')
        self.assertEqual(len([p for p in self.scratch.iterdir()]), 2)

    def test_default_space_limits_are_documented_values(self):
        self.assertEqual(bridge.BuildScratch.CACHE_BYTES, 12 * 1024**3)
        self.assertEqual(bridge.BuildScratch.HEADROOM_BYTES, 20 * 1024**3)
        self.assertEqual(bridge.BuildScratch.BUDGET_BYTES, 24 * 1024**3)

    @requires_build_cache
    def test_admission_uses_the_policy_limits(self):
        # #1092: the daemon-supplied limits, not the class defaults, gate
        # admission. A 5 GiB headroom (far below the 20 GiB default) admits a
        # build the default would refuse.
        gib = 1024**3
        limits = {'headroom_bytes': 5 * gib, 'cache_bytes': 12 * gib, 'budget_bytes': 30 * gib}
        policy = self.policy(build_scratch_limits=limits)
        self.assertIsNone(policy._scratch.limits_error)
        self.assertEqual(policy._scratch.headroom_bytes, 5 * gib)
        self.assertEqual(policy._scratch.budget_bytes, 30 * gib)
        cache = 64 * 1024**2  # the helper shrinks the actual image to this
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=5 * gib + cache - 4096)
        with self.assertRaises(bridge.Readiness) as raised:
            policy.run_command('cargo build')
        self.assertIn('JARVIS_READINESS:build_scratch_space', str(raised.exception))
        self.assertEqual(list(self.scratch.iterdir()), [])
        self.assertEqual(self.calls, [])
        policy._scratch.statvfs = self.fake_statvfs(free_bytes=5 * gib + cache + 4096)
        policy.run_command('cargo build')
        self.assertEqual(len(self.calls), 1)

    def test_invalid_policy_limits_fail_builds_closed_with_a_named_readiness(self):
        # #1092: an out-of-range limit fails closed under a named category and
        # creates no session/image; it is never silently clamped.
        gib = 1024**3
        bad = {'headroom_bytes': 20 * gib, 'cache_bytes': 12 * gib, 'budget_bytes': 4 * gib}
        policy = self.policy(build_scratch_limits=bad)
        self.assertIsNotNone(policy._scratch.limits_error)
        (self.root / 'note.md').write_text('synthetic')
        self.assertEqual(policy.read('note.md'), 'synthetic', 'other tools stay available')
        with self.assertRaises(bridge.Readiness) as raised:
            policy.run_command('cargo build')
        self.assertIn('JARVIS_READINESS:build_scratch_limits', str(raised.exception))
        self.assertEqual(list(self.scratch.iterdir()), [], 'no session or image is created')
        self.assertEqual(self.calls, [])

    def test_profile_environment_cannot_set_the_limits(self):
        # #1092: the GiB knobs are honoured only from the daemon environment,
        # which the daemon folds into build_scratch_limits. The same names
        # smuggled through a profile/preset environment are ignored.
        policy = self.policy(environment={
            'AUGMENTAGENT_BUILD_SCRATCH_HEADROOM_GIB': '1',
            'AUGMENTAGENT_BUILD_SCRATCH_IMAGE_CAP_GIB': '1',
            'AUGMENTAGENT_BUILD_SCRATCH_BUDGET_GIB': '1',
        })
        self.assertIsNone(policy._scratch.limits_error)
        self.assertEqual(policy._scratch.headroom_bytes, bridge.BuildScratch.HEADROOM_BYTES)
        self.assertEqual(policy._scratch.budget_bytes, bridge.BuildScratch.BUDGET_BYTES)

    @requires_build_cache
    def test_host_volume_full_after_a_build_is_a_named_readiness_error(self):
        policy = self.policy()
        def fills_the_volume(*args, **kwargs):
            policy._scratch.statvfs = self.fake_statvfs(free_bytes=0)
            raise self.fake_vm.Unavailable('VM did not produce a trusted command result')
        self.fake_vm.run = staticmethod(fills_the_volume)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo build'}}})
        text = response['content'][0]['text']
        self.assertTrue(text.startswith('[runner=vm] JARVIS_READINESS:build_cache_full'), text)
        self.assertIn(str(self.scratch), text)

    @requires_build_cache
    def test_guest_reporting_a_full_cache_image_is_a_named_readiness_error(self):
        policy = self.policy()
        def image_full(*args, **kwargs):
            raise self.fake_vm.Unavailable('VM build cache is full')
        self.fake_vm.run = staticmethod(image_full)
        with self.assertRaises(bridge.Readiness) as raised:
            policy.run_command('cargo build')
        self.assertIn('JARVIS_READINESS:build_cache_full', str(raised.exception))
        self.assertIn('build-cache.img', str(raised.exception))

    @requires_build_cache
    def test_controller_vm_timeout_reaches_the_model_as_execution_failure(self):
        policy = self.policy()
        def deadline(*args, **kwargs):
            raise self.fake_vm.CommandTimedOut('SYNTHETIC_PRIVATE_DEADLINE_DETAIL')
        self.fake_vm.run = staticmethod(deadline)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test', 'timeout': 1}}})
        self.assertTrue(response['isError'])
        text = response['content'][0]['text']
        self.assertTrue(text.startswith('[runner=vm] JARVIS_EXECUTION:command_timeout '), text)
        self.assertNotIn('SYNTHETIC_PRIVATE', text)
        self.assertNotIn('Operation denied', text)
        self.assertNotIn('JARVIS_READINESS:', text, 'an executed timeout is not a preflight refusal')

    @requires_build_cache
    def test_controller_cleanup_failure_reaches_the_model_without_becoming_a_profile_refusal(self):
        policy = self.policy()
        def unverified(*args, **kwargs):
            raise self.fake_vm.CleanupUnverified('SYNTHETIC_PRIVATE_CLEANUP_PATH')
        self.fake_vm.run = staticmethod(unverified)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test', 'timeout': 1}}})
        self.assertTrue(response['isError'])
        text = response['content'][0]['text']
        self.assertTrue(text.startswith('[runner=vm] JARVIS_EXECUTION:cleanup_unverified '), text)
        self.assertNotIn('SYNTHETIC_PRIVATE', text)
        self.assertNotIn('Operation denied', text)
        self.assertNotIn('command_timeout', text)
        self.assertNotIn('JARVIS_READINESS:', text)

    @requires_build_cache
    def test_cleanup_hold_refuses_a_second_build_without_storage_configuration(self):
        policy=self.policy();calls=[]
        def unverified(*args,**kwargs):
            calls.append(Path(args[1]))
            if len(calls)==1:raise self.fake_vm.CleanupUnverified('synthetic unknown descendants')
            return {'exit_code':0,'stdout':'','stderr':''}
        self.fake_vm.run=staticmethod(unverified);server=bridge.Server(policy)
        request={'method':'tools/call','params':{'name':'Bash','arguments':{'command':'cargo test'}}}
        first=server.dispatch(request);second=server.dispatch(request)
        self.assertTrue(first['isError'])
        self.assertEqual(len(calls),1,'cleanup hold dispatched a second VM build')
        self.assertTrue(second['isError']);self.assertIn('cleanup_unverified',second['content'][0]['text'])

    @requires_build_cache
    def test_cleanup_hold_retains_workspace_and_session_after_close(self):
        policy=self.policy();seen={}
        def unverified(runtime,workspace,*args,**kwargs):
            seen['workspace']=Path(workspace)
            raise self.fake_vm.CleanupUnverified('synthetic unknown descendants')
        self.fake_vm.run=staticmethod(unverified)
        response=bridge.Server(policy).dispatch({'method':'tools/call','params':{'name':'Bash','arguments':{'command':'cargo test'}}})
        self.assertTrue(response['isError']);session=policy._scratch.session
        self.assertTrue(seen['workspace'].is_dir(),'unknown live VM lost its workspace')
        policy.close()
        self.assertTrue(session.is_dir(),'bridge close removed an unverified VM session')
        self.assertTrue(seen['workspace'].is_dir(),'bridge close removed an unverified VM workspace')

    @requires_build_cache
    def test_failed_prelaunch_marker_write_does_not_create_a_cleanup_hold(self):
        from unittest.mock import patch
        policy=self.policy();original=bridge.json.dump
        def no_space(value,*args,**kwargs):
            if isinstance(value,dict) and 'receipt' in value:raise OSError('synthetic prelaunch marker write failure')
            return original(value,*args,**kwargs)
        with patch.object(bridge.json,'dump',side_effect=no_space):
            response=bridge.Server(policy).dispatch({'method':'tools/call','params':{
                'name':'Bash','arguments':{'command':'cargo test'}}})
        self.assertTrue(response['isError']);self.assertEqual(self.calls,[],'marker failure dispatched a VM')
        self.assertFalse(policy._scratch.cleanup_pending(),'known prelaunch failure left an uncertain execution hold')
        self.assertNotIn('[runner=',response['content'][0]['text'],'marker write failure claimed a process started')
        policy.run_command('cargo test');self.assertEqual(len(self.calls),1,'prelaunch storage recovery could not proceed')

    @requires_build_cache
    def test_marker_lookup_failure_cannot_release_retained_workspace(self):
        from unittest.mock import patch
        policy=self.policy();seen={}
        def unverified(runtime,workspace,*args,**kwargs):
            seen['workspace']=Path(workspace)
            raise self.fake_vm.CleanupUnverified('synthetic unknown descendants')
        self.fake_vm.run=staticmethod(unverified)
        response=bridge.Server(policy).dispatch({'method':'tools/call','params':{
            'name':'Bash','arguments':{'command':'cargo test'}}})
        self.assertTrue(response['isError']);marker=policy._scratch.session/policy._scratch.CLEANUP_MARKER
        original=bridge.os.lstat
        def unavailable(path,*args,**kwargs):
            if Path(path)==marker:raise PermissionError('synthetic marker lookup failure')
            return original(path,*args,**kwargs)
        with patch.object(bridge.os,'lstat',side_effect=unavailable):policy.close()
        self.assertTrue(seen['workspace'].is_dir(),'failed marker lookup was treated as verified cleanup')

    @requires_build_cache
    def test_cleanup_hold_survives_a_new_bridge_policy(self):
        first=self.policy();calls=[]
        def unverified(*args,**kwargs):
            calls.append(1)
            raise self.fake_vm.CleanupUnverified('synthetic unknown descendants')
        self.fake_vm.run=staticmethod(unverified)
        request={'method':'tools/call','params':{'name':'Bash','arguments':{'command':'cargo test'}}}
        self.assertTrue(bridge.Server(first).dispatch(request)['isError']);first.close()
        second=self.policy();response=bridge.Server(second).dispatch(request)
        self.assertEqual(len(calls),1,'a new bridge policy bypassed the retained cleanup hold')
        self.assertTrue(response['isError']);self.assertIn('cleanup_unverified',response['content'][0]['text'])

    @requires_build_cache
    def test_live_inflight_command_reports_busy_without_calling_it_failed_cleanup(self):
        policy=self.policy();policy._scratch.open()
        private=policy._scratch.tmp/'jarvis-vm-build-inflight';private.mkdir(mode=0o700)
        policy._scratch.command_cleanup(private/'cleanup-complete')
        second=self.policy();response=bridge.Server(second).dispatch({'method':'tools/call','params':{
            'name':'Bash','arguments':{'command':'cargo test'}}})
        self.assertTrue(response['isError'])
        self.assertIn('JARVIS_READINESS:build_storage_busy',response['content'][0]['text'])
        self.assertNotIn('cleanup_unverified',response['content'][0]['text']);self.assertEqual(self.calls,[])
        self.assertTrue(policy._scratch.cleanup_pending(),'busy observation mutated the live command marker')
        # Fixture has not launched a process, so end this pre-launch marker.
        policy._scratch.command_cleanup()

    @requires_build_cache
    def test_cleanup_hold_releases_only_for_its_exact_private_receipt(self):
        policy=self.policy();seen=[]
        def run(runtime,workspace,*args,**kwargs):
            seen.append(Path(kwargs['cleanup_receipt']))
            if len(seen)==1:raise self.fake_vm.CleanupUnverified('synthetic unknown descendants')
            return {'exit_code':0,'stdout':'','stderr':''}
        self.fake_vm.run=staticmethod(run);server=bridge.Server(policy)
        request={'method':'tools/call','params':{'name':'Bash','arguments':{'command':'cargo test'}}}
        self.assertTrue(server.dispatch(request)['isError'])
        unrelated=policy._scratch.tmp/'unrelated-receipt';unrelated.write_bytes(b'all-descendants-reaped\n');unrelated.chmod(0o600)
        for receipt in [b'all-descendants-reaped\r\n',b'all-descendants-reaped',b'incomplete\n']:
            seen[0].write_bytes(receipt);seen[0].chmod(0o600)
            self.assertTrue(server.dispatch(request)['isError']);self.assertEqual(len(seen),1)
        seen[0].write_bytes(b'all-descendants-reaped\n');seen[0].chmod(0o600)
        self.assertFalse(server.dispatch(request).get('isError',False));self.assertEqual(len(seen),2)
        self.assertFalse(policy._scratch.cleanup_pending())
        session=policy._scratch.session;policy.close();self.assertFalse(session.exists())

    @requires_build_cache
    def test_verified_supervisor_failure_is_fixed_execution_diagnostic(self):
        policy = self.policy()
        def failed(*args, **kwargs):
            raise self.fake_vm.ExecutionFailed('SYNTHETIC_PRIVATE_SUPERVISOR_DETAIL')
        self.fake_vm.run = staticmethod(failed)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test'}}})
        text = response['content'][0]['text']
        self.assertTrue(response['isError'])
        self.assertTrue(text.startswith('[runner=vm] JARVIS_EXECUTION:supervisor_failure '), text)
        self.assertNotIn('SYNTHETIC_PRIVATE', text)
        self.assertNotIn('Operation denied', text)
        self.assertNotIn('JARVIS_READINESS:', text)

    @requires_build_cache
    def test_supervisor_failure_evidence_outlives_the_session_and_stays_private(self):
        """#3259: the log tail goes to a private directory under the scratch root."""
        policy = self.policy(); seen = {}
        def failed(*args, **kwargs):
            seen['evidence'] = kwargs['failure_evidence']; seen['scratch'] = kwargs['scratch_dir']
            raise self.fake_vm.ExecutionFailed('SYNTHETIC_PRIVATE_SUPERVISOR_DETAIL')
        self.fake_vm.run = staticmethod(failed)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test'}}})
        text = response['content'][0]['text']
        self.assertTrue(text.startswith('[runner=vm] JARVIS_EXECUTION:supervisor_failure '), text)
        self.assertNotIn('SYNTHETIC_PRIVATE', text)
        evidence = Path(seen['evidence'])
        self.assertEqual(evidence, self.scratch / 'supervisor-failures')
        self.assertFalse(self.under(evidence, policy._scratch.session), 'evidence would be deleted with the session')
        self.assertNotIn('supervisor-failures', text, 'the public diagnostic does not name private evidence')

    @requires_build_cache
    def test_guest_error_text_cannot_impersonate_a_controller_supervisor_failure(self):
        policy = self.policy()
        def failed(*args, **kwargs):
            raise self.fake_vm.Unavailable('VM execution failed')
        self.fake_vm.run = staticmethod(failed)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test'}}})
        self.assertTrue(response['isError'])
        self.assertNotIn('JARVIS_EXECUTION:supervisor_failure', response['content'][0]['text'])

    @requires_build_cache
    def test_guest_nonzero_exit_codes_remain_command_results(self):
        for status in (1, 125, 137):
            with self.subTest(guest_status=status):
                def failed(*args, **kwargs):
                    return {'exit_code': status, 'stdout': '', 'stderr': 'synthetic guest failure'}
                self.fake_vm.run = staticmethod(failed)
                result = self.policy().run_vm_build(['cargo', 'test'], 1)
                self.assertEqual(result['exit_code'], status)
                self.assertEqual(result['stderr'], 'synthetic guest failure')

    @requires_build_cache
    def test_guest_error_text_cannot_impersonate_a_controller_timeout(self):
        policy = self.policy()
        def guest_error(*args, **kwargs):
            raise self.fake_vm.Unavailable('VM command timed out')
        self.fake_vm.run = staticmethod(guest_error)
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo test'}}})
        self.assertTrue(response['isError'])
        self.assertNotIn('JARVIS_EXECUTION:command_timeout', response['content'][0]['text'])

    @requires_build_cache
    def test_non_deadline_controller_cleanup_proof_is_classified_through_dispatch(self):
        from codex_build_vm_test import BuildScratchPlacementTests, vm
        # Keep the real controller's exception identities through the VM shim.
        # The controller fixture supervises a fake process; no KVM run is claimed.
        self.fake_vm.Unavailable = vm.Unavailable
        self.fake_vm.CommandTimedOut = vm.CommandTimedOut
        self.fake_vm.CleanupUnverified = vm.CleanupUnverified
        self.fake_vm.ExecutionFailed = vm.ExecutionFailed
        for receipt, status, cleanup_failed in [(None, 125, True), (None, 0, True),
                ('incomplete\n', 0, True), ('all-descendants-reaped\r\n', 0, True),
                ('all-descendants-reaped\r', 0, True), ('all-descendants-reaped\n', 125, False)]:
            with self.subTest(receipt=receipt, supervisor_status=status):
                def controller(*args, **kwargs):
                    raise BuildScratchPlacementTests().deadline_fixture(receipt, status, expired=False)
                self.fake_vm.run = staticmethod(controller)
                # Each independent controller scenario gets its own scratch;
                # an earlier unknown-cleanup case must not admit another run.
                case_scratch=Path(self.temp.name)/('case-'+str(len(list(Path(self.temp.name).glob('case-*')))))
                case_scratch.mkdir(mode=0o700)
                response = bridge.Server(self.policy(build_scratch_dir=str(case_scratch))).dispatch({'method': 'tools/call', 'params': {
                    'name': 'Bash', 'arguments': {'command': 'cargo test'}}})
                self.assertTrue(response['isError'])
                text = response['content'][0]['text']
                self.assertTrue(text.startswith('[runner=vm] '), text)
                self.assertEqual('JARVIS_EXECUTION:cleanup_unverified ' in text, cleanup_failed, text)
                self.assertNotIn('JARVIS_EXECUTION:command_timeout', text)
                self.assertNotIn('Operation denied', text)
                if not cleanup_failed:
                    self.assertTrue(text.startswith('[runner=vm] JARVIS_EXECUTION:supervisor_failure '), text)

    @requires_build_cache
    def test_two_cargo_calls_in_a_session_reuse_the_target_directory(self):
        import os
        policy = self.policy()
        policy.run_command('cargo build')
        policy.run_command('cargo test')
        first, second = self.calls
        # The target directory and Cargo home live in this one image.
        self.assertEqual(first['build_cache'], second['build_cache'])
        self.assertNotEqual(first['workspace'], second['workspace'], 'sources are still a fresh snapshot')
        image = Path(first['build_cache'])
        self.assertEqual(image.stat().st_mode & 0o777, 0o600)
        self.assertEqual(image.stat().st_size, 64 * 1024**2)
        self.assertLess(image.stat().st_blocks * 512, image.stat().st_size, 'the image is sparse')
        with open(image, 'rb') as handle:
            handle.seek(1024 + 56)
            self.assertEqual(handle.read(2), b'\x53\xef', 'an ext filesystem the guest can mount')

    @requires_build_cache
    def test_session_close_removes_its_scratch_and_records_its_owner(self):
        import os
        policy = self.policy()
        policy.run_command('cargo build')
        sessions = [path for path in self.scratch.iterdir() if path.name.startswith('jarvis-vm-session-')]
        self.assertEqual(len(sessions), 1)
        owner = json.loads((sessions[0] / 'owner.json').read_text())
        self.assertEqual(owner['pid'], os.getpid())
        self.assertEqual(owner['start_time'], bridge.process_start_time(os.getpid()))
        policy.close()
        self.assertEqual(list(self.scratch.iterdir()), [])

    @requires_build_cache
    def test_build_commands_default_to_the_configured_timeout(self):
        server = bridge.Server(self.policy(build_timeout_secs=600))
        server.execute('Bash', {'command': 'cargo build'})
        self.assertEqual(self.calls[-1]['timeout'], 600)
        server.execute('Bash', {'command': 'cargo build', 'timeout': 30})
        self.assertEqual(self.calls[-1]['timeout'], 30, 'an explicit timeout is honoured')
        policy = self.policy(build_timeout_secs=5000)
        policy.run_command('cargo build')
        self.assertEqual(self.calls[-1]['timeout'], 900, 'capped at the tool maximum')
        del_config = self.policy(build_timeout_secs=None)
        del_config.run_command('cargo build')
        self.assertGreaterEqual(self.calls[-1]['timeout'], bridge.BUILD_TIMEOUT_DEFAULT)
        self.assertGreaterEqual(bridge.BUILD_TIMEOUT_DEFAULT, 600)

    @requires_build_cache
    def test_registry_is_never_copied_on_the_host(self):
        policy = self.policy()
        copies = []
        original = bridge.copy_dependency_tree
        bridge.copy_dependency_tree = lambda *args, **kwargs: copies.append(args)
        self.addCleanup(setattr, bridge, 'copy_dependency_tree', original)
        policy.run_command('cargo build')
        policy.run_command('cargo test')
        self.assertEqual(copies, [], 'the guest seeds its Cargo home from the read-only registry mount')
        self.assertEqual(sorted(p.name for p in policy._scratch.session.iterdir()),
                         ['build-cache.img', 'owner.json', 'tmp'])

    def test_snapshot_preserves_source_mtimes_so_cargo_fingerprints_stay_fresh(self):
        import os
        source = self.root / 'lib.rs'; source.write_text('pub fn synthetic() {}\n')
        os.utime(source, ns=(1_000_000_000_123, 1_000_000_000_456))
        snapshot = bridge.BuildSnapshot(self.policy(), self.scratch / 'snapshot')
        self.assertEqual((snapshot.root / 'lib.rs').stat().st_mtime_ns, 1_000_000_000_456)

    def test_scratch_readiness_is_raised_before_the_command_starts(self):
        policy = self.policy(build_scratch_dir=str(Path(self.temp.name) / 'absent'))
        response = bridge.Server(policy).dispatch({'method': 'tools/call', 'params': {
            'name': 'Bash', 'arguments': {'command': 'cargo build'}}})
        self.assertNotIn('[runner=', response['content'][0]['text'])

    @unittest.skipUnless(__import__('os').environ.get('JARVIS_TEST_SANDBOX_CONFIG')
                         and __import__('os').environ.get('JARVIS_TEST_BUILD_SCRATCH'),
                         'requires a provisioned private sandbox runtime and a scratch root')
    def test_real_vm_second_cargo_build_in_a_session_is_incremental(self):
        import os, time
        # A cached registry dependency makes a cold build visibly longer.
        (self.root / 'Cargo.toml').write_text('[package]\nname="synthetic-incremental"\nversion="0.1.0"\nedition="2021"\n'
                                              '[dependencies]\nserde={version="=1.0.228",features=["derive"]}\n')
        (self.root / 'src').mkdir()
        (self.root / 'src/lib.rs').write_text('#[derive(serde::Serialize)] pub struct Pair { pub a: u64, pub b: u64 }\n'
                                              'pub fn add(pair: &Pair) -> u64 { pair.a + pair.b }\n'
                                              '#[test] fn adds() { assert_eq!(add(&Pair { a: 2, b: 2 }), 4); }\n')
        policy = bridge.Policy({'cwd': str(self.root), 'read_roots': [str(self.root)],
            'write_roots': [str(self.root)], 'allowed_tools': ['Read', 'Write', 'Bash(cargo *)'],
            'build_vm_config': os.environ['JARVIS_TEST_SANDBOX_CONFIG'],
            'build_scratch_dir': os.environ['JARVIS_TEST_BUILD_SCRATCH'], 'build_timeout_secs': 600})
        self.addCleanup(policy.close)
        timings, outcomes = [], []
        for command in ('cargo test --offline', 'cargo test --offline'):
            started = time.monotonic()
            outcome = policy.run_command(command)
            timings.append(time.monotonic() - started)
            outcomes.append(outcome)
            self.assertEqual(outcome['exit_code'], 0, outcome)
            self.assertIn('1 passed', outcome['stdout'])
        print(f'\nSYNTHETIC_VM_TIMINGS first={timings[0]:.1f}s second={timings[1]:.1f}s')
        self.assertIn('Compiling serde', outcomes[0]['stderr'])
        self.assertNotIn('Compiling', outcomes[1]['stderr'], 'second build must reuse the session target')
        self.assertLess(timings[1], timings[0])
        self.assertEqual(list(self.default_tmp.iterdir()), [])


class TransportTests(unittest.TestCase):
    def test_bridge_survives_launcher_thread_exit_while_parent_process_is_alive(self):
        import queue
        import threading
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary)
            config=root/'policy.json'
            config.write_text(json.dumps({'cwd':str(root),'read_roots':[str(root)],
                'write_roots':[],'allowed_tools':['Read']}))
            config.chmod(0o600)
            launched=queue.Queue()
            def launch():
                child=subprocess.Popen([sys.executable,str(SPEC.origin),str(config)],
                    stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
                child.stdin.write(json.dumps({'jsonrpc':'2.0','id':1,'method':'initialize'})+'\n');child.stdin.flush()
                initialized=child.stdout.readline()
                launched.put((child,initialized))
            thread=threading.Thread(target=launch);thread.start();thread.join(timeout=10)
            self.assertFalse(thread.is_alive())
            child,initialized=launched.get(timeout=1)
            try:
                self.assertIn('result',json.loads(initialized))
                child.stdin.write(json.dumps({'jsonrpc':'2.0','id':2,'method':'ping'})+'\n');child.stdin.flush()
                response=child.stdout.readline()
                self.assertTrue(response,'bridge died when only its launcher thread exited')
                self.assertEqual(json.loads(response)['id'],2)
            finally:
                child.terminate();child.communicate(timeout=5)

    def test_bridge_stops_when_parent_process_exits_even_if_stdin_stays_open(self):
        self.check_parent_lifetime(False)

    def test_bridge_without_pidfd_stops_when_parent_exits_with_stdin_open(self):
        self.check_parent_lifetime(True)

    def check_parent_lifetime(self, without_pidfd):
        import os
        import select
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);config=root/'policy.json'
            config.write_text(json.dumps({'cwd':str(root),'read_roots':[str(root)],
                'write_roots':[],'allowed_tools':['Read']}));config.chmod(0o600)
            # A separate inherited pipe remains open in this test process, so
            # EOF alone cannot provide the lifecycle guarantee being tested.
            read_fd,write_fd=os.pipe()
            program="""import json,os,subprocess,sys
command=[sys.executable,sys.argv[1],sys.argv[2]]
if sys.argv[4]=='True':
    command=[sys.executable,'-c',"import os,runpy,sys; os.__dict__.pop('pidfd_open',None); sys.argv=sys.argv[1:]; runpy.run_path(sys.argv[0],run_name='__main__')",sys.argv[1],sys.argv[2]]
child=subprocess.Popen(command,stdin=int(sys.argv[3]),stdout=subprocess.PIPE)
ready=child.stdout.readline()
assert 'result' in json.loads(ready)
print(child.pid,flush=True)
sys.stdin.readline()
"""
            parent=subprocess.Popen([sys.executable,'-c',program,str(SPEC.origin),str(config),str(read_fd),str(without_pidfd)],
                stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,pass_fds=(read_fd,),text=True)
            pidfd=None
            exit_queue=None
            try:
                os.write(write_fd,(json.dumps({'jsonrpc':'2.0','id':1,'method':'initialize'})+'\n').encode())
                line=parent.stdout.readline()
                self.assertTrue(line, 'bridge failed to initialize')
                pid=int(line)
                if hasattr(os, 'pidfd_open'):
                    pidfd=os.pidfd_open(pid)
                else:
                    exit_queue=select.kqueue()
                    exit_queue.control([select.kevent(pid, filter=select.KQ_FILTER_PROC,
                        flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT)], 0, 0)
                parent.communicate('exit\n',timeout=5)
                if pidfd is not None:
                    watcher=select.poll();watcher.register(pidfd,select.POLLIN)
                    ended=watcher.poll(5000)
                else:
                    ended=exit_queue.control([], 1, 5)
                self.assertTrue(ended,'bridge outlived its parent process')
            finally:
                os.close(read_fd);os.close(write_fd)
                if exit_queue is not None:
                    exit_queue.close()
                if pidfd is not None:
                    import signal
                    try: signal.pidfd_send_signal(pidfd,signal.SIGKILL)
                    except ProcessLookupError: pass
                    os.close(pidfd)
                if parent.poll() is None:
                    parent.kill();parent.communicate(timeout=5)

    def test_stdio_exposes_only_declared_tools_and_denies_unknown_calls(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'workspace'
            root.mkdir()
            (root / 'note.txt').write_text('synthetic note')
            config = Path(tmp) / 'policy.json'
            config.write_text(json.dumps({'cwd': str(root), 'read_roots': [str(root)],
                                         'write_roots': [], 'allowed_tools': ['Read']}))
            config.chmod(0o600)
            messages = [
                {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {}},
                {'jsonrpc': '2.0', 'id': 2, 'method': 'tools/list'},
                {'jsonrpc': '2.0', 'id': 3, 'method': 'tools/call',
                 'params': {'name': 'Read', 'arguments': {'file_path': 'note.txt'}}},
                {'jsonrpc': '2.0', 'id': 4, 'method': 'tools/call',
                 'params': {'name': 'Write', 'arguments': {'file_path': 'bad.txt', 'content': 'bad'}}},
            ]
            run = subprocess.run([sys.executable, '-I', str(SPEC.origin), str(config)],
                                 input=''.join(json.dumps(m)+'\n' for m in messages),
                                 capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, 0, run.stderr)
            replies = [json.loads(line) for line in run.stdout.splitlines()]
            self.assertEqual(len(replies), 4)
            self.assertEqual([t['name'] for t in replies[1]['result']['tools']], ['Read'])
            self.assertEqual(replies[2]['result']['content'][0]['text'], 'synthetic note')
            self.assertTrue(replies[3]['result']['isError'])
            self.assertFalse((root / 'bad.txt').exists())



class ReadAllowanceTests(unittest.TestCase):
    """#1045: single-file Read exceptions outside the read roots.

    The query preset's scope guard lets Claude Read inbound attachment temp
    files (`/tmp/aa-{txt,img,doc}-<id>-<idx>.<ext>`, `$AUGMENTAGENT_IMESSAGE_TMP_DIR/<name>`).
    The bridge admits the same reads as policy allowances: Read only, one
    named directory, one pattern-matched leaf. The directory is world-writable
    in production, so the leaf must be a private, unshared regular file owned by
    this process's user. A synthetic directory stands in for /tmp here.
    The daemon writes attachments under umask 0002 (0664, its own group).
    """
    PATTERN = r'aa-(txt|img|doc)-[0-9]+-[0-9]+\.[a-zA-Z0-9]+'

    def setUp(self):
        import os
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name).resolve()
        self.root = self.base / 'wiki'
        self.root.mkdir()
        self.inbox = self.base / 'inbox'
        self.inbox.mkdir(mode=0o700)
        self.outside = self.base / 'outside.txt'
        self.outside.write_text('SYNTHETIC_PRIVATE')
        self.attachment = self.private(self.inbox / 'aa-txt-7-0.md', 'SYNTHETIC_ATTACHMENT')
        self.policy = self.make_policy()
        self.addCleanup(os.chmod, self.inbox, 0o700)

    @staticmethod
    def private(path, text):
        path.write_text(text)
        path.chmod(0o600)
        return path

    def allowance(self, directory=None, pattern=None, tools=('Read',)):
        return {'tools': list(tools), 'directory': str(directory or self.inbox),
                'name_pattern': pattern or self.PATTERN}

    def make_policy(self, allowances=None, tools=('Read', 'Write', 'Edit', 'Glob', 'Grep'), **extra):
        config = {'cwd': str(self.root), 'read_roots': [str(self.root)], 'write_roots': [str(self.root)],
                  'allowed_tools': list(tools),
                  'read_allowances': [self.allowance()] if allowances is None else allowances}
        config.update(extra)
        return bridge.Policy(config)

    def assertDeniedRead(self, path, policy=None):
        server = bridge.Server(policy or self.policy)
        with self.assertRaises(bridge.Denied, msg=str(path)):
            server.call('Read', {'file_path': str(path)})
        response = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Read', 'arguments': {'file_path': str(path)}}})
        self.assertTrue(response.get('isError'), str(path))
        self.assertNotIn('SYNTHETIC', json.dumps(response))

    def test_allowed_attachment_reads_as_original_text_and_image(self):
        import base64
        server = bridge.Server(self.policy)
        response = server.dispatch({'method': 'tools/call', 'params': {
            'name': 'Read', 'arguments': {'file_path': str(self.attachment)}}})
        self.assertFalse(response.get('isError', False), response)
        self.assertEqual(response['content'][0]['text'], 'SYNTHETIC_ATTACHMENT')
        self.assertEqual(server.call('Read', {'file_path': str(self.attachment), 'offset': 1, 'limit': 1}),
                         'SYNTHETIC_ATTACHMENT')
        pixel = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEElEQVR4nGNgYPiPAw0pCQCpcD/BFMrqcwAAAABJRU5ErkJggg==')
        image = self.inbox / 'aa-img-7-1.png'
        image.write_bytes(pixel)
        image.chmod(0o600)
        result = server.call('Read', {'file_path': str(image)})
        self.assertEqual(result['content'][0]['mimeType'], 'image/png')
        self.assertEqual(base64.b64decode(result['content'][0]['data']), pixel)

    def test_allowance_grants_read_only_never_search_write_or_edit(self):
        server = bridge.Server(self.policy)
        for tool, arguments in [
            ('Glob', {'pattern': '*', 'path': str(self.inbox)}),
            ('Glob', {'pattern': 'aa-txt-*', 'path': str(self.base)}),
            ('Grep', {'pattern': 'SYNTHETIC', 'path': str(self.inbox)}),
            ('Grep', {'pattern': 'SYNTHETIC', 'path': str(self.attachment)}),
            ('Write', {'file_path': str(self.attachment), 'content': 'UNAUTHORIZED'}),
            ('Write', {'file_path': str(self.inbox / 'aa-txt-8-0.md'), 'content': 'UNAUTHORIZED'}),
            ('Edit', {'file_path': str(self.attachment), 'old_string': 'SYNTHETIC', 'new_string': 'UNAUTHORIZED'}),
        ]:
            with self.subTest(tool=tool, arguments=arguments):
                response = server.dispatch({'method': 'tools/call', 'params': {'name': tool, 'arguments': arguments}})
                self.assertTrue(response.get('isError'), response)
                self.assertNotIn('SYNTHETIC', json.dumps(response))
        self.assertEqual(self.attachment.read_text(), 'SYNTHETIC_ATTACHMENT')
        self.assertFalse((self.inbox / 'aa-txt-8-0.md').exists())
        # The allowance never implies the Read tool itself.
        self.assertDeniedRead(self.attachment, self.make_policy(tools=('Glob',)))

    def test_allowance_rejects_lookalike_names_and_path_tricks(self):
        for name in ('aa-txt-..', 'aa-txt-a-0.md', 'aa-pdf-7-0.md', 'aa-txt-7-0.md.bak', 'aa-txt-7-0.',
                     'lookalike.txt', 'aa-txt-7-0'):
            self.private(self.inbox / name, 'SYNTHETIC_OUTSIDE_SCOPE')
        (self.inbox / 'nested').mkdir()
        self.private(self.inbox / 'nested' / 'aa-txt-7-0.md', 'SYNTHETIC_OUTSIDE_SCOPE')
        (self.base / 'inbox-evil').mkdir()
        self.private(self.base / 'inbox-evil' / 'aa-txt-7-0.md', 'SYNTHETIC_OUTSIDE_SCOPE')
        inbox = str(self.inbox)
        for path in [
            inbox + '/aa-txt-..', inbox + '/aa-txt-a-0.md', inbox + '/aa-pdf-7-0.md',
            inbox + '/aa-txt-7-0.md.bak', inbox + '/aa-txt-7-0.', inbox + '/aa-txt-7-0',
            inbox + '/aa-txt-7-0.md/../lookalike.txt', inbox + '/aa-txt-7-0.md/../../outside.txt',
            inbox + '/aa-txt-7-0.md/../aa-txt-7-0.md', inbox + '//aa-txt-7-0.md', inbox + '/./aa-txt-7-0.md',
            inbox + '/nested/aa-txt-7-0.md', inbox + '/nested/../aa-txt-7-0.md', inbox + '-evil/aa-txt-7-0.md',
            '../inbox/aa-txt-7-0.md', 'aa-txt-7-0.md', inbox + '/aa-txt-7-0.md\x00', inbox + '/aa-txt-7-0.md/',
        ]:
            with self.subTest(path=path):
                self.assertDeniedRead(path)
        # A one-segment name pattern (the iMessage session dir's) also fits `.` and `..`.
        session = self.make_policy([self.allowance(pattern=r'[A-Za-z0-9._-]+')])
        self.assertEqual(session.read(str(self.attachment)), 'SYNTHETIC_ATTACHMENT')
        for path in (inbox + '/..', inbox + '/.', inbox + '/../outside.txt', inbox + '/nested/aa-txt-7-0.md'):
            with self.subTest(path=path):
                self.assertDeniedRead(path, session)

    def test_allowance_refuses_planted_links_and_shared_or_special_files(self):
        import os
        os.symlink(self.outside, self.inbox / 'aa-txt-8-0.md')
        os.symlink(self.attachment, self.inbox / 'aa-txt-8-1.md')
        os.link(self.outside, self.inbox / 'aa-txt-9-0.md')
        self.private(self.inbox / 'aa-txt-10-1.md', 'SYNTHETIC_SHARED').chmod(0o666)
        self.private(self.inbox / 'aa-txt-10-2.md', 'SYNTHETIC_SHARED').chmod(0o602)
        os.mkfifo(self.inbox / 'aa-txt-11-0.md', 0o600)
        (self.inbox / 'aa-txt-12-0.md').mkdir()
        names = ['aa-txt-8-0.md', 'aa-txt-8-1.md', 'aa-txt-9-0.md', 'aa-txt-10-1.md', 'aa-txt-10-2.md',
                 'aa-txt-11-0.md', 'aa-txt-12-0.md', 'aa-txt-13-0.md']
        # Group write through a group other than the daemon's own.
        other_groups = [group for group in os.getgroups() if group != os.getgid()]
        if other_groups:
            shared = self.private(self.inbox / 'aa-txt-10-0.md', 'SYNTHETIC_SHARED')
            os.chown(shared, -1, other_groups[0])
            shared.chmod(0o660)
            names.append(shared.name)
        for name in names:
            with self.subTest(name=name):
                self.assertDeniedRead(self.inbox / name)
        # The hard-linked inode is refused even though the model reached it by an allowed name.
        self.assertEqual(os.stat(self.outside).st_nlink, 2)

    def test_daemon_umask_attachment_is_readable(self):
        # umask 0002: the daemon's own attachments are 0664 in its primary group.
        import os
        # A BSD host gives a new file the group of its parent directory, not the
        # daemon's primary group: reproduce that where a second group exists, and
        # state the group the policy accepts rather than inheriting one.
        foreign = next((group for group in os.getgroups() if group != os.getgid()), None)
        if foreign is not None:
            os.chown(self.attachment, -1, foreign)
        os.chown(self.attachment, -1, os.getgid())
        self.attachment.chmod(0o664)
        self.assertEqual(os.stat(self.attachment).st_gid, os.getgid())
        self.assertEqual(bridge.Server(self.policy).call('Read', {'file_path': str(self.attachment)}),
                         'SYNTHETIC_ATTACHMENT')

    def test_allowance_refuses_files_owned_by_another_user(self):
        import os
        import stat
        uid, gid = os.getuid(), os.getgid()
        def info(mode=stat.S_IFREG | 0o600, links=1, owner=uid, group=gid):
            return os.stat_result((mode, 1, 1, links, owner, group, 5, 0, 0, 0))
        def permitted(metadata):
            return bridge.allowance_file_permitted(metadata, uid, gid)
        self.assertTrue(permitted(info()))
        self.assertTrue(permitted(info(mode=stat.S_IFREG | 0o664)), 'daemon umask 0002, own group')
        self.assertFalse(permitted(info(owner=uid + 1)), 'foreign owner')
        self.assertFalse(permitted(info(owner=uid + 1, mode=stat.S_IFREG | 0o644)), 'foreign owner, not writable')
        self.assertFalse(permitted(info(owner=0)), 'root-owned')
        self.assertFalse(permitted(info(mode=stat.S_IFREG | 0o660, group=gid + 1)), 'writable by another group')
        self.assertFalse(permitted(info(mode=stat.S_IFREG | 0o602)), 'world-writable')
        self.assertFalse(permitted(info(mode=stat.S_IFREG | 0o666)), 'world-writable, own group')
        self.assertFalse(permitted(info(links=2)), 'hard link')
        self.assertFalse(permitted(info(mode=stat.S_IFLNK | 0o777)), 'symlink')
        self.assertFalse(permitted(info(mode=stat.S_IFDIR | 0o700)), 'directory')
        # End to end with a real file another user owns, when the host has one.
        system = Path('/etc/hostname')
        try:
            real = os.lstat(system)
        except OSError:
            self.skipTest('no foreign-owned regular file fixture on this host')
        if not stat.S_ISREG(real.st_mode) or real.st_nlink != 1 or real.st_uid == uid or uid == 0:
            self.skipTest('no foreign-owned regular file fixture on this host')
        policy = self.make_policy([self.allowance(directory=system.parent, pattern='hostname')])
        self.assertDeniedRead(system, policy)

    def test_allowance_directory_opens_without_symlinks_and_must_not_be_shared(self):
        import os
        os.symlink(self.inbox, self.base / 'inbox-link')
        os.symlink(self.base, self.base / 'alias')
        for directory in (self.base / 'inbox-link', self.base / 'alias' / 'inbox'):
            with self.subTest(directory=directory):
                policy = self.make_policy([self.allowance(directory=directory)])
                self.assertDeniedRead(directory / 'aa-txt-7-0.md', policy)
        self.inbox.chmod(0o777)
        self.assertDeniedRead(self.attachment)
        self.inbox.chmod(0o770)
        self.assertDeniedRead(self.attachment)
        # A sticky shared directory, like /tmp, protects entries of other owners.
        self.inbox.chmod(0o1777)
        self.assertEqual(bridge.Server(self.policy).call('Read', {'file_path': str(self.attachment)}),
                         'SYNTHETIC_ATTACHMENT')

    def test_malformed_allowances_fail_closed(self):
        valid = self.allowance()
        for entries in [
            {}, 'aa-txt', [str(self.inbox)],
            [dict(valid, tools=['Read', 'Glob'])], [dict(valid, tools=['Grep'])], [dict(valid, tools='Read')],
            [dict(valid, tools=[])], [dict(valid, directory='/')], [dict(valid, directory='relative/inbox')],
            [dict(valid, directory=str(self.inbox) + '/')], [dict(valid, directory=str(self.inbox) + '/../inbox')],
            [dict(valid, directory='/' + str(self.inbox))], [dict(valid, directory=str(self.inbox) + '/.')],
            [dict(valid, directory=str(self.inbox) + '\x00')], [dict(valid, directory=None)],
            [dict(valid, name_pattern='(')], [dict(valid, name_pattern=7)], [dict(valid, name_pattern='')],
            [dict(valid, recursive=True)], [{'tools': ['Read'], 'directory': str(self.inbox)}],
        ]:
            with self.subTest(entries=entries), self.assertRaises(bridge.Denied):
                self.make_policy(entries)

    def test_handoff_state_cannot_match_a_read_allowance(self):
        with self.assertRaisesRegex(bridge.Denied, 'outside model tool scopes'):
            self.make_policy(handoff_path=str(self.inbox / 'aa-txt-99-0.md'))


class InspectBuildReadinessTests(unittest.TestCase):
    """#2532: a policy the bridge refuses must name why, not only `mcp_start`."""

    def inspect(self, policy):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'policy.json'
            path.write_text(json.dumps(policy(Path(temp))))
            result = subprocess.run([sys.executable, '-I', str(Path(__file__).parents[1] / 'codex-tool-bridge.py'),
                                     '--inspect-build-readiness', str(path)],
                                    capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_refused_write_grant_reports_the_denial(self):
        def policy(temp):
            work = temp / 'work'
            work.mkdir()
            (work / 'AGENTS.md').write_text('x')
            return {'cwd': str(work), 'write_roots': [], 'write_files': [str(work / 'AGENTS.md')],
                    'autoship_in_place_writes': True, 'allowed_tools': ['Bash(cargo *)']}
        report = self.inspect(policy)
        self.assertEqual(report, {'ready': False, 'category': 'mcp_start',
                                  'detail': 'Denied: credential and control files cannot be admitted'})

    def test_unexpected_error_reports_only_its_type(self):
        report = self.inspect(lambda temp: {'cwd': str(temp / 'PRIVATE-missing-cwd')})
        self.assertEqual(report, {'ready': False, 'category': 'mcp_start', 'detail': 'FileNotFoundError'})


if __name__ == '__main__':
    unittest.main()
