// The lab side of `sync`, driven through its stdin protocol without Docker. Run with `node --test tests/*.test.cjs`.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { createHash } = require('node:crypto');

const SCRIPT = fs.readFileSync(path.join(__dirname, '../crates/sqa-docker/src/sync.cjs'), 'utf8');

function workspace(t) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sqa-sync-test-'));
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const at = name => path.join(root, name);
    return {
        root,
        live: name => at(path.join('live', name)),
        read: name => fs.readFileSync(at(path.join('live', name)), 'utf8'),
        write(name, text) {
            fs.mkdirSync(path.dirname(at(name)), { recursive: true });
            fs.writeFileSync(at(name), text);
        },
        index: () => JSON.parse(fs.readFileSync(at('.sqa-live.json'), 'utf8')).sort(),
        /** Every path under the workspace with its contents, to prove nothing changed. */
        snapshot: () =>
            fs
                .readdirSync(root, { recursive: true, withFileTypes: true })
                .map(e => path.join(e.parentPath, e.name))
                .sort()
                .map(p => [path.relative(root, p), fs.lstatSync(p).isFile() ? fs.readFileSync(p, 'utf8') : null]),
        /** `files` maps a path to its text, or to `{ text, exec }`. `end` replaces the contents and confirmation sent. */
        sync: (files, end) => sync(root, files, end),
    };
}

async function sync(cwd, files, end) {
    const contents = Object.values(files).map(f => Buffer.from(f.text ?? f));
    const header = Buffer.from(
        JSON.stringify(
            Object.entries(files).map(([name, f], i) => [
                name,
                [...createHash('sha256').update(contents[i]).digest()],
                Boolean(f.exec),
                contents[i].length,
            ]),
        ),
    );
    const size = Buffer.alloc(4);
    size.writeUInt32BE(header.length);
    const child = spawn(process.execPath, ['-e', SCRIPT], { cwd });
    let [stdout, stderr, sent] = ['', '', false];
    // The script may fail and exit before it reads everything.
    child.stdin.on('error', () => {});
    child.stderr.on('data', data => (stderr += data));
    child.stdout.on('data', data => {
        stdout += data;
        if (sent || !stdout.includes('\n')) return;
        sent = true;
        const body = Buffer.concat(JSON.parse(stdout.split('\n')[0]).map(i => contents[i]));
        child.stdin.end(end ? end(body) : Buffer.concat([body, Buffer.from([1])]));
    });
    child.stdin.write(Buffer.concat([size, header]));
    const code = await new Promise(resolve => child.on('close', resolve));
    const [copied, removed] = stdout.trim().split('\n').filter(Boolean).map(line => JSON.parse(line));
    return { code, copied: copied?.length, removed, stderr };
}

const ok = (copied, removed) => ({ code: 0, copied, removed, stderr: '' });

test('copies everything once and then only what changed', async t => {
    const ws = workspace(t);
    const files = { 'a file': 'one', 'src/deep/ñ.js': 'two', empty: '' };
    assert.deepEqual(await ws.sync(files), ok(3, 0));
    assert.deepEqual([ws.read('a file'), ws.read('src/deep/ñ.js'), ws.read('empty')], ['one', 'two', '']);
    assert.deepEqual(ws.index(), Object.keys(files).sort());
    const before = ws.snapshot();
    assert.deepEqual(await ws.sync(files), ok(0, 0));
    assert.deepEqual(ws.snapshot(), before);
    // Same size, so only the digest tells them apart.
    assert.deepEqual(await ws.sync({ ...files, 'a file': 'uno' }), ok(1, 0));
    assert.equal(ws.read('a file'), 'uno');
});

test('restores managed files that the lab edited or deleted', async t => {
    const ws = workspace(t);
    await ws.sync({ a: 'one', b: 'two' });
    fs.writeFileSync(ws.live('a'), 'modified in the lab');
    fs.rmSync(ws.live('b'));
    assert.deepEqual(await ws.sync({ a: 'one', b: 'two' }), ok(2, 0));
    assert.deepEqual([ws.read('a'), ws.read('b')], ['one', 'two']);
});

test('copies a file again when only its executable bit changes', async t => {
    const ws = workspace(t);
    const executable = () => (fs.statSync(ws.live('run')).mode & 0o111) !== 0;
    await ws.sync({ run: 'x' });
    assert.equal(executable(), false);
    assert.deepEqual(await ws.sync({ run: { text: 'x', exec: true } }), ok(1, 0));
    assert.equal(executable(), true);
    assert.deepEqual(await ws.sync({ run: 'x' }), ok(1, 0));
    assert.equal(executable(), false);
});

test('removes only what it copied and prunes the folders left empty', async t => {
    const ws = workspace(t);
    await ws.sync({ keep: 'k', 'a/b/c/file': '1', 'gen/file': '2', gone: '3' });
    ws.write('live/gen/report', 'made in the lab');
    fs.rmSync(ws.live('gone'));
    assert.deepEqual(await ws.sync({ keep: 'k' }), ok(0, 3));
    assert.deepEqual(fs.readdirSync(ws.live('.')).sort(), ['gen', 'keep']);
    assert.deepEqual(fs.readdirSync(ws.live('gen')), ['report']);
    assert.deepEqual(ws.index(), ['keep']);
});

test('swaps a file for a folder and back', async t => {
    const ws = workspace(t);
    await ws.sync({ x: 'file' });
    assert.deepEqual(await ws.sync({ 'x/y': 'inside' }), ok(1, 1));
    assert.equal(ws.read('x/y'), 'inside');
    assert.deepEqual(await ws.sync({ x: 'file' }), ok(1, 1));
    assert.equal(ws.read('x'), 'file');
});

test('handles more files than one pipe buffer holds', async t => {
    const ws = workspace(t);
    const files = Object.fromEntries(Array.from({ length: 300 }, (_, i) => [`many/${i}`, `${i}`.repeat(1000)]));
    assert.deepEqual(await ws.sync(files), ok(300, 0));
    assert.equal(ws.read('many/299'), '299'.repeat(1000));
});

test('rejects paths that could leave the workspace', async t => {
    for (const name of ['../escape', 'a/../../escape', './a', 'a//b', '/abs', 'a/']) {
        const ws = workspace(t);
        await ws.sync({ keep: 'k' });
        const before = ws.snapshot();
        const result = await ws.sync({ keep: 'k', [name]: 'x' });
        assert.equal(result.code, 1, name);
        assert.match(result.stderr, /Ruta inválida/, name);
        assert.deepEqual(ws.snapshot(), before, name);
    }
});

test('does not write or delete through links made in the lab', async t => {
    const ws = workspace(t);
    ws.write('outside/file', 'safe');
    await ws.sync({ 'dir/file': 'x', keep: 'k' });
    fs.rmSync(ws.live('dir'), { recursive: true });
    fs.symlinkSync('../outside', ws.live('dir'));
    const before = ws.snapshot();
    for (const files of [{ 'dir/file': 'new', keep: 'k' }, { 'dir/other': 'new', keep: 'k' }, { keep: 'k' }]) {
        const result = await ws.sync(files);
        assert.equal(result.code, 1);
        assert.match(result.stderr, /Enlace en el destino: live\/dir/);
        assert.deepEqual(ws.snapshot(), before);
    }
});

test('refuses a live folder that is a link', async t => {
    const ws = workspace(t);
    ws.write('outside/file', 'safe');
    fs.symlinkSync('outside', path.join(ws.root, 'live'));
    const result = await ws.sync({ file: 'x' });
    assert.equal(result.code, 1);
    assert.match(result.stderr, /Destino live inválido/);
    assert.equal(fs.readFileSync(path.join(ws.root, 'outside/file'), 'utf8'), 'safe');
});

test('reports a generated file with the name of a new one instead of overwriting it', async t => {
    const ws = workspace(t);
    await ws.sync({ a: '1' });
    ws.write('live/report', 'made in the lab');
    const before = ws.snapshot();
    const result = await ws.sync({ a: '2', report: 'from the host' });
    assert.equal(result.code, 1);
    assert.match(result.stderr, /Archivo ajeno a SQA: report/);
    assert.deepEqual(ws.snapshot(), before);
});

test('an interrupted transfer changes nothing', async t => {
    const ws = workspace(t);
    await ws.sync({ a: 'one', old: 'x' });
    const before = ws.snapshot();
    for (const [end, error] of [
        [body => body.subarray(0, -1), /Transferencia incompleta/],
        [() => Buffer.alloc(0), /Transferencia incompleta/],
        [body => body, /Transferencia incompleta/],
        [body => Buffer.concat([body, Buffer.from([0])]), /Transferencia sin confirmar/],
    ]) {
        const result = await ws.sync({ a: 'edited', b: 'new' }, end);
        assert.equal(result.code, 1);
        assert.match(result.stderr, error);
        // Also covers the stage folder, which lives beside live/.
        assert.deepEqual(ws.snapshot(), before);
    }
    assert.deepEqual(await ws.sync({ a: 'edited', b: 'new' }), ok(2, 1));
});

test('a folder with generated files that becomes a file is a conflict found before any change', {
    todo: 'bug: sqa-container-c8u',
}, async t => {
    const ws = workspace(t);
    await ws.sync({ 'b/x': '1', k: '0' });
    ws.write('live/b/generated', 'made in the lab');
    const before = ws.snapshot();
    const result = await ws.sync({ b: 'file', k: '1', z: '2' });
    assert.equal(result.code, 1);
    assert.deepEqual(ws.snapshot(), before);
});

test('deleting a file on the host that the lab turned into a folder does not block sync', {
    todo: 'bug: sqa-container-7yk',
}, async t => {
    const ws = workspace(t);
    await ws.sync({ a: '1', k: '0' });
    fs.rmSync(ws.live('a'));
    ws.write('live/a/generated', 'made in the lab');
    const result = await ws.sync({ k: '1' });
    assert.equal(result.code, 0, result.stderr);
    assert.equal(ws.read('k'), '1');
    assert.equal(ws.read('a/generated'), 'made in the lab');
});
