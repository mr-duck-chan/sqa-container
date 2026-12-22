// SQA's own analyzers, run on the host against small fixtures. Run with `node --test tests/*.test.cjs`.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const MB = 1024 * 1024;

/** A project folder. `files` maps a path to its text, or to a byte count for a sparse file. */
function project(t, files = {}) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sqa-scripts-test-'));
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    for (const [name, content] of Object.entries(files)) {
        const file = path.join(root, name);
        fs.mkdirSync(path.dirname(file), { recursive: true });
        fs.writeFileSync(file, typeof content === 'number' ? '' : content);
        if (typeof content === 'number') fs.truncateSync(file, content);
    }
    return root;
}

/** Asynchronous, so a test can keep a server listening meanwhile. */
function run(script, cwd, { args = [], env = {}, timeout } = {}) {
    const child = spawn(process.execPath, [path.join(__dirname, '../tools/bin', script), ...args], {
        cwd,
        env: { ...process.env, ...env },
        timeout,
    });
    let [stdout, stderr] = ['', ''];
    child.stdout.on('data', data => (stdout += data));
    child.stderr.on('data', data => (stderr += data));
    return new Promise(resolve => child.on('close', (code, signal) => resolve({ code, signal, stdout, stderr })));
}

async function report(script, cwd, options) {
    const result = await run(script, cwd, options);
    assert.equal(result.code, 0, `${result.signal} ${result.stderr}`);
    // The whole stdout must be the report: `check` parses it as is.
    return JSON.parse(result.stdout);
}

const rules = ({ findings }) => findings.map(f => f.rule);
const pkg = (name, version) => JSON.stringify({ name, version });

/** Puts a fake `bun` with this shell body first in PATH. */
function fakeBun(root, body) {
    const bin = path.join(root, '.bin');
    fs.mkdirSync(bin);
    fs.writeFileSync(path.join(bin, 'bun'), `#!/bin/sh\necho "$@" > bun-args\n${body}\n`, { mode: 0o755 });
    return { PATH: [bin, path.dirname(process.execPath), process.env.PATH].join(path.delimiter) };
}

// sqa-deps

test('deps: a project without package.json or node_modules has no findings', async t => {
    const empty = { files: null, findings: [] };
    assert.deepEqual(await report('sqa-deps.cjs', project(t)), empty);
    assert.deepEqual(
        await report('sqa-deps.cjs', project(t, { 'package.json': '{"dependencies":{"next":"1"}}' })),
        empty,
    );
    assert.deepEqual(
        await report('sqa-deps.cjs', project(t, { 'package.json': '{}', 'node_modules/a/package.json': '{}' })),
        empty,
    );
});

test('deps: warns about production dependencies over 10 MB', async t => {
    const root = project(t, {
        'package.json': JSON.stringify(
            {
                dependencies: { limit: '1', over: '1', '@scope/big': '1', missing: '1' },
                devDependencies: { dev: '1' },
            },
            null,
            2,
        ),
        'node_modules/limit/data': 10 * MB,
        'node_modules/over/data': 10 * MB + 1,
        'node_modules/@scope/big/a/data': 8 * MB,
        'node_modules/@scope/big/b/data': 7.5 * MB,
        'node_modules/dev/data': 50 * MB,
    });
    const warning = { file: 'package.json', column: null, severity: 'warning', rule: 'heavy-dependency' };
    assert.deepEqual(await report('sqa-deps.cjs', root), {
        files: null,
        findings: [
            { ...warning, line: 4, message: 'over ocupa 10.0 MB en node_modules' },
            { ...warning, line: 5, message: '@scope/big ocupa 15.5 MB en node_modules' },
        ],
    });
});

test('deps: warns about listed packages installed in several versions', async t => {
    const root = project(t, {
        'package.json': JSON.stringify({ dependencies: { ms: '2', same: '1' }, devDependencies: { '@s/dup': '1' } }, null, 2),
        'node_modules/ms/package.json': pkg('ms', '2.1.3'),
        'node_modules/debug/package.json': pkg('debug', '2.6.9'),
        'node_modules/debug/node_modules/ms/package.json': pkg('ms', '2.0.0'),
        // Installed twice in one version.
        'node_modules/same/package.json': pkg('same', '1.0.0'),
        'node_modules/debug/node_modules/same/package.json': pkg('same', '1.0.0'),
        'node_modules/@s/dup/package.json': pkg('@s/dup', '1.0.0'),
        'node_modules/@s/other/package.json': pkg('@s/other', '1.0.0'),
        'node_modules/@s/other/node_modules/@s/dup/package.json': pkg('@s/dup', '3.0.0'),
        // Nobody listed it, so its versions are not the project's decision.
        'node_modules/transitive/package.json': pkg('transitive', '1.0.0'),
        'node_modules/debug/node_modules/transitive/package.json': pkg('transitive', '2.0.0'),
    });
    const { findings } = await report('sqa-deps.cjs', root);
    assert.deepEqual(
        findings.map(f => [f.line, f.severity, f.rule, f.message]).sort(),
        [
            [3, 'warning', 'duplicate-dependency', 'ms instalado en 2 versiones: 2.0.0, 2.1.3'],
            [7, 'warning', 'duplicate-dependency', '@s/dup instalado en 2 versiones: 1.0.0, 3.0.0'],
        ],
    );
});

test('deps: skips hidden folders, loose files and broken manifests', async t => {
    const root = project(t, {
        'package.json': JSON.stringify({ dependencies: { a: '1' } }),
        'node_modules/a/package.json': pkg('a', '1.0.0'),
        'node_modules/.cache/package.json': pkg('a', '2.0.0'),
        'node_modules/.package-lock.json': '{}',
        'node_modules/broken/package.json': '{',
        'node_modules/broken/node_modules/b/package.json': pkg('b', '1.0.0'),
        'node_modules/no-manifest/index.js': '',
    });
    assert.deepEqual(rules(await report('sqa-deps.cjs', root)), []);
});

test('deps: finds duplicates in the isolated layout Bun uses for workspaces', async t => {
    // What `bun install` 1.5.0 creates with `linker = "isolated"`.
    const root = project(t, {
        'package.json': JSON.stringify({ dependencies: { ms: '2.1.3', debug: '2.6.9' } }),
        'node_modules/.bun/ms@2.1.3/node_modules/ms/package.json': pkg('ms', '2.1.3'),
        'node_modules/.bun/ms@2.0.0/node_modules/ms/package.json': pkg('ms', '2.0.0'),
        'node_modules/.bun/debug@2.6.9/node_modules/debug/package.json': pkg('debug', '2.6.9'),
    });
    const modules = path.join(root, 'node_modules');
    fs.symlinkSync('.bun/ms@2.1.3/node_modules/ms', path.join(modules, 'ms'));
    fs.symlinkSync('.bun/debug@2.6.9/node_modules/debug', path.join(modules, 'debug'));
    fs.symlinkSync('../../ms@2.0.0/node_modules/ms', path.join(modules, '.bun/debug@2.6.9/node_modules/ms'));
    assert.deepEqual(rules(await report('sqa-deps.cjs', root)), ['duplicate-dependency']);
});

test('deps: follows links to workspaces and scoped packages, and skips the broken ones', async t => {
    const root = project(t, {
        'package.json': JSON.stringify({ dependencies: { web: '1', ms: '2', '@s/a': '1' } }),
        'node_modules/ms/package.json': pkg('ms', '2.1.3'),
        'node_modules/loose': '',
        'node_modules/@loose': '',
        'node_modules/@s/loose': '',
        'node_modules/.bun/@s+a@1.0.0/node_modules/@s/a/package.json': pkg('@s/a', '1.0.0'),
        'node_modules/.bun/@s+a@1.0.0/node_modules/ms/package.json': pkg('ms', '1.0.0'),
        'packages/web/package.json': pkg('web', '1.0.0'),
        'packages/web/node_modules/ms/package.json': pkg('ms', '2.0.0'),
        // Next to a linked workspace, but not installed.
        'packages/old/package.json': pkg('web', '0.1.0'),
    });
    for (const [link, target] of Object.entries({
        'node_modules/web': '../packages/web',
        'node_modules/@s/a': '../.bun/@s+a@1.0.0/node_modules/@s/a',
        'packages/web/node_modules/root': '../../..',
        'node_modules/gone': 'missing',
        'node_modules/@gone': 'missing',
        'node_modules/@s/gone': 'missing',
        'node_modules/loop': 'loop',
        'node_modules/file': 'loose',
    }))
        fs.symlinkSync(target, path.join(root, link));
    const { findings } = await report('sqa-deps.cjs', root);
    assert.deepEqual(
        findings.map(f => [f.line, f.message]),
        [[1, 'ms instalado en 3 versiones: 1.0.0, 2.0.0, 2.1.3']],
    );
});

test('deps: finds duplicates in workspaces the root does not link', {
    skip: !fs.globSync && 'needs Node 22',
}, async t => {
    for (const workspaces of [['packages/*'], { packages: ['packages/*'] }]) {
        const root = project(t, {
            'package.json': JSON.stringify({ workspaces, dependencies: { ms: '2' } }),
            'node_modules/ms/package.json': pkg('ms', '2.1.3'),
            'packages/README.md': '',
            'packages/web/node_modules/ms/package.json': pkg('ms', '2.0.0'),
        });
        assert.deepEqual(rules(await report('sqa-deps.cjs', root)), ['duplicate-dependency']);
    }
});

test('deps: reads manifests that start with a BOM', async t => {
    const manifest = JSON.stringify({ scripts: { ms: 'ms' }, devDependencies: { ms: '2' } }, null, 2);
    const root = project(t, {
        'package.json': `\uFEFF${manifest}`,
        'node_modules/ms/package.json': pkg('ms', '2.1.3'),
        'node_modules/debug/node_modules/ms/package.json': `\uFEFF${pkg('ms', '2.0.0')}`,
    });
    const { findings } = await report('sqa-deps.cjs', root);
    assert.deepEqual(findings.map(f => [f.line, f.rule]), [[6, 'duplicate-dependency']]);
});

test('deps: points at the dependency, not at a script with the same name', async t => {
    const root = project(t, {
        'package.json': JSON.stringify({ scripts: { next: 'next dev' }, dependencies: { next: '15' } }, null, 2),
        'node_modules/next/data': 11 * MB,
    });
    const { findings } = await report('sqa-deps.cjs', root);
    assert.deepEqual(findings.map(f => f.line), [6]);
});

// sqa-rsc

/** Rules found in a client component with this body. */
async function client(t, body, files = {}) {
    return report('sqa-rsc.cjs', project(t, { 'a.tsx': `'use client'\n${body}\n`, ...files }));
}

test('rsc: recognizes the directive only at the top of the file', async t => {
    const files = {
        'double.js': '"use client"\nimport "fs"; useX();',
        'single.jsx': "'use client';\nimport 'fs'; useX();",
        'blank.ts': '\uFEFF\n\n  "use client"\nimport "fs"; useX();',
        'comments.tsx': '// @ts-nocheck\n/* license\n * text */\n"use client"\nimport "fs"; useX();',
        'none.tsx': 'import "fs";',
        'late.tsx': 'import "fs";\n"use client"',
        'commented.tsx': '// "use client"\nimport "fs";',
        'mixed.tsx': `"use client'\nimport "fs";`,
        'server.tsx': '"use server"\nimport "fs";',
    };
    const { files: count, findings } = await report('sqa-rsc.cjs', project(t, files));
    assert.equal(count, Object.keys(files).length);
    assert.deepEqual(findings.map(f => f.file).sort(), ['blank.ts', 'comments.tsx', 'double.js', 'single.jsx']);
});

test('rsc: reports server modules in every import form', async t => {
    for (const code of [
        'import "server-only";',
        'import fs from "fs";',
        'import type from "fs";',
        'import type, { join } from "path";',
        'export type A = string;\nimport fs from "fs";',
        'import type { Stats } from "fs";\nimport fs from "fs";',
        "import fs from 'node:fs';",
        'import * as path from "path";',
        'import {\n  readFile,\n} from "fs/promises";',
        'const fs = await import("node:fs");',
        'const fs = require( "fs" );',
        'export { join } from "path";',
        'export * from "node:path";',
    ]) {
        const { findings } = await client(t, `${code}\nuseX();`);
        assert.deepEqual(findings.map(f => [f.severity, f.rule]), [['error', 'server-import-in-client']], code);
    }
});

test('rsc: accepts relative, alias and light package imports', async t => {
    const code = ['./fs', '../path', '/abs/fs', '@/fs', '~/fs', 'fs-extra', 'not-installed', 'light/sub']
        .map(spec => `import "${spec}";`)
        .join('\n');
    const { findings } = await client(t, `${code}\nuseX();`, { 'node_modules/light/data': 10 * MB });
    assert.deepEqual(findings, []);
});

test('rsc: measures the package behind scoped and subpath imports', async t => {
    const { findings } = await client(t, 'import "big/icons/x";\nimport "@s/big/sub";\nimport "@s/small";\nuseX();', {
        'node_modules/big/deep/data': 11 * MB,
        'node_modules/@s/big/data': 12 * MB,
        'node_modules/@s/small/data': 1,
    });
    assert.deepEqual(
        findings.map(f => [f.line, f.severity, f.rule, f.message]),
        [
            [2, 'warning', 'heavy-client-import', 'componente cliente importa big (11.0 MB en node_modules)'],
            [3, 'warning', 'heavy-client-import', 'componente cliente importa @s/big (12.0 MB en node_modules)'],
        ],
    );
});

test('rsc: gives the line and column of each finding, counted from 1', async t => {
    const { findings } = await client(t, '\n  import "fs";');
    assert.deepEqual(
        findings.map(f => [f.file, f.rule, f.line, f.column]),
        [
            ['a.tsx', 'server-import-in-client', 3, 3],
            ['a.tsx', 'unneeded-use-client', 1, 2],
        ],
    );
});

test('rsc: any client feature justifies the directive', async t => {
    for (const code of [
        'const [a] = useState(0);',
        'const a = useMyStore ();',
        'const ref = useRef<HTMLDivElement>(null);',
        '<button onClick={go} />',
        '<input\n  onChange={go} />',
        'window.x', 'document.title', 'localStorage.x', 'sessionStorage.x', 'navigator.language',
        'export const Theme = createContext(null);',
        'export * from "./tabs";',
        'export { Tabs, List } from "./tabs";',
        'export {\n  Tabs,\n} from "./tabs";',
    ])
        assert.deepEqual((await client(t, code)).findings, [], code);
    for (const code of ['export const A = () => <p>hi</p>;', 'const user = 1;', 'export { a };', 'export function A<T extends Component>(p: T) {}'])
        assert.deepEqual(rules(await client(t, code)), ['unneeded-use-client'], code);
});

test('rsc: walks sources only, outside dependencies, builds and hidden folders', async t => {
    const bad = '"use client"\nimport "fs";\nuseX();';
    const skipped = ['node_modules/a/i.js', 'dist/a.js', 'build/a.js', 'out/a.js', 'coverage/a.js', '.next/a.js', 'src/dist/a.js', 'types.d.ts', 'a.css', 'a.json'];
    const read = ['src/deep/a.tsx', 'b.js', 'c.jsx', 'd.ts', 'e.mjs', 'f.cjs', 'g.mts', 'h.cts'];
    const root = project(t, Object.fromEntries([...skipped, ...read].map(name => [name, bad])));
    const { files, findings } = await report('sqa-rsc.cjs', root);
    assert.equal(files, read.length);
    assert.deepEqual(findings.map(f => f.file).sort(), [...read].sort());
    assert.deepEqual(await report('sqa-rsc.cjs', project(t)), { files: 0, findings: [] });
});

test('rsc: a file that starts with many block comments is read in time', async t => {
    const root = project(t, { 'types.js': `${'/** @typedef {string} A */\n'.repeat(32)}export {};\n` });
    const { signal } = await run('sqa-rsc.cjs', root, { timeout: 3000 });
    assert.equal(signal, null, 'killed after 3 s');
});

test('rsc: type-only imports are erased and never reach the browser', async t => {
    for (const code of [
        'import type { Stats } from "node:fs";',
        'export type { Stats } from "node:fs";',
        'import type {\n  Stats,\n} from "node:fs";',
        'import type fs from "node:fs";',
        'import type * as fs from "node:fs";',
        'export type * from "node:fs";',
    ])
        assert.deepEqual((await client(t, `${code}\nuseX();`)).findings, [], code);
});

for (const [name, code] of [
    ['error boundaries', 'export class B extends React.Component { static getDerivedStateFromError() { return {}; } }'],
    ['class components', 'export class A<T> extends PureComponent<Props<T>> {}'],
    ['dynamic imports without SSR', 'export default dynamic(() => import("./map"), { ssr: false });'],
    ['namespace re-exports', 'export * as Tabs from "./tabs";'],
])
    test(`rsc: ${name} need the directive`, async t => {
        assert.deepEqual((await client(t, code)).findings, []);
    });

// sqa-build

test('build: does nothing without a build script', async t => {
    for (const files of [{}, { 'package.json': '{}' }, { 'package.json': '{"scripts":{"test":"x"}}' }]) {
        const root = project(t, files);
        const env = fakeBun(root, 'exit 1');
        assert.deepEqual(await report('sqa-build.cjs', root, { env }), { files: null, findings: [] });
        assert.ok(!fs.existsSync(path.join(root, 'bun-args')));
    }
});

test('build: runs the script and keeps its output off the report', async t => {
    const root = project(t, { 'package.json': '{"scripts":{"build":"x"}}' });
    const result = await run('sqa-build.cjs', root, { env: fakeBun(root, 'echo out; echo err >&2') });
    assert.deepEqual(JSON.parse(result.stdout), { files: null, findings: [] });
    assert.equal(result.stderr, 'out\nerr\n');
    assert.equal(fs.readFileSync(path.join(root, 'bun-args'), 'utf8'), 'run build\n');
});

test('build: reports failures, telling the lack of memory apart', async t => {
    for (const [body, rule, text] of [
        ['exit 3', 'build-failed', /terminó con 3;.*\.env\.sqa/],
        ['kill -TERM $$', 'build-failed', /terminó con SIGTERM/],
        ['exit 134', 'build-out-of-memory', /sin memoria/],
    ]) {
        const root = project(t, { 'package.json': '{"scripts":{"build":"x"}}' });
        const { findings } = await report('sqa-build.cjs', root, { env: fakeBun(root, body) });
        const { message, ...rest } = findings[0];
        assert.equal(findings.length, 1, body);
        assert.deepEqual(rest, { file: 'package.json', line: null, column: null, severity: 'error', rule }, body);
        assert.match(message, text);
    }
});

test('build: reads a package.json with a byte order mark', async t => {
    const root = project(t, { 'package.json': '\ufeff{"scripts":{"build":"x"}}' });
    assert.deepEqual(await report('sqa-build.cjs', root, { env: fakeBun(root, 'exit 0') }), { files: null, findings: [] });
    assert.equal(fs.readFileSync(path.join(root, 'bun-args'), 'utf8'), 'run build\n');
});

test('build: a broken package.json fails the analyzer instead of passing', async t => {
    const { code, stdout } = await run('sqa-build.cjs', project(t, { 'package.json': '{' }));
    assert.notEqual(code, 0);
    assert.equal(stdout, '');
});

// sqa-env

test('env: passes the variables and hides the raw file', async t => {
    const SQA_ENV = `# comment\nA=1\nexport B='x y'\nC="l1\nl2"\n\nLITERAL='$HOME'\nEMPTY=\nOLD=new\n`;
    const names = ['A', 'B', 'C', 'LITERAL', 'EMPTY', 'OLD', 'KEPT', 'SQA_ENV'];
    const { code, stdout } = await run('sqa-env.cjs', project(t), {
        args: [process.execPath, '-e', `console.log(JSON.stringify(${JSON.stringify(names)}.map(n => process.env[n] ?? null)))`],
        env: { SQA_ENV, OLD: 'old', KEPT: 'kept' },
    });
    assert.equal(code, 0);
    assert.deepEqual(JSON.parse(stdout), ['1', 'x y', 'l1\nl2', '$HOME', '', 'new', 'kept', null]);
});

test('env: reads files with Windows line endings', async t => {
    const { stdout } = await run('sqa-env.cjs', project(t), {
        args: [process.execPath, '-p', 'JSON.stringify([process.env.A, process.env.B])'],
        env: { SQA_ENV: 'A=1\r\nB="x y"\r\n' },
    });
    assert.deepEqual(JSON.parse(stdout), ['1', 'x y']);
});

test('env: keeps the arguments and the exit code', async t => {
    const args = ['a b', '', '$(echo no)', '--flag'];
    const code = 'console.log(JSON.stringify(process.argv.slice(1))); process.exit(7)';
    const result = await run('sqa-env.cjs', project(t), {
        args: [process.execPath, '-e', code, '--', ...args],
        env: { SQA_ENV: '' },
    });
    assert.equal(result.code, 7);
    assert.deepEqual(JSON.parse(result.stdout), args);
});

test('env: a killed or missing program is a failure', async t => {
    const env = { SQA_ENV: '' };
    const killed = await run('sqa-env.cjs', project(t), {
        args: [process.execPath, '-e', 'process.kill(process.pid, "SIGKILL")'],
        env,
    });
    assert.equal(killed.code, 1);
    const missing = await run('sqa-env.cjs', project(t), { args: ['sqa-missing-program'], env });
    assert.notEqual(missing.code, 0);
    assert.match(missing.stderr, /ENOENT/);
});

// sqa-load: port 3000 is fixed, so these run one after another and skip if something already uses it.

const connects = host =>
    new Promise(resolve => {
        const socket = net.connect(3000, host);
        socket.once('connect', () => (socket.destroy(), resolve(true)));
        socket.once('error', () => resolve(false));
    });
const listening = async () => (await connects('127.0.0.1')) || connects('::1');

const GOOD = { requests: { average: 500, total: 5000 }, latency: { p99: 4 }, non2xx: 0, errors: 0 };

/** Runs sqa-load with a fake autocannon that records its options and returns `result`. */
async function load(t, start, result = GOOD, host = '127.0.0.1') {
    const root = project(t, {
        'package.json': '{"scripts":{"start":"x"}}',
        'server.js': `
            require('fs').writeFileSync('server-env', process.env.PORT + ' ' + process.env.NODE_ENV);
            console.log('server noise');
            require('http').createServer((_, res) => res.end('ok')).listen(process.env.PORT, '${host}');
            setTimeout(() => (require('fs').writeFileSync('survived', ''), process.exit()), 5000);`,
        'tools/autocannon/index.js': `module.exports = async options => {
            require('fs').writeFileSync('autocannon', JSON.stringify(options));
            const result = ${JSON.stringify(result)};
            if (!result) throw Error('autocannon failed');
            return result;
        };`,
    });
    const env = { ...fakeBun(root, start), SQA_TOOLS: path.join(root, 'tools') };
    const read = name => fs.readFileSync(path.join(root, name), 'utf8');
    const done = await run('sqa-load.cjs', root, { env });
    // A server left running holds our stderr, so `run` only returns once it gives up by itself.
    assert.ok(!fs.existsSync(path.join(root, 'survived')), 'the project server outlived sqa-load');
    return { ...done, read };
}

// A grandchild holds the port, as with a real `start` script: killing only `bun` would leave it.
const SERVE = 'node server.js & wait';

const loadTest = (name, body) =>
    test(name, async t => ((await listening()) ? t.skip('port 3000 is in use') : body(t)));

test('load: does nothing without a start script', async t => {
    for (const files of [{}, { 'package.json': '{}' }, { 'package.json': '{"scripts":{"build":"x"}}' }]) {
        const root = project(t, files);
        const env = fakeBun(root, 'exit 1');
        assert.deepEqual(await report('sqa-load.cjs', root, { env }), { files: null, findings: [] });
        assert.ok(!fs.existsSync(path.join(root, 'bun-args')));
    }
});

test('load: does not measure whatever already uses the port', async t => {
    if (!(await listening())) {
        const other = net.createServer(socket => socket.destroy());
        await new Promise(resolve => other.listen(3000, '127.0.0.1', resolve));
        t.after(() => other.close());
    }
    const { code, stdout, read } = await load(t, SERVE);
    assert.equal(code, 0);
    assert.deepEqual(rules(JSON.parse(stdout)), ['load-port-busy']);
    assert.throws(() => read('bun-args'), { code: 'ENOENT' });
});

loadTest('load: measures a healthy server and stops it', async t => {
    const { code, stdout, stderr, read } = await load(t, SERVE);
    assert.equal(code, 0, stderr);
    assert.deepEqual(JSON.parse(stdout), { files: null, findings: [] });
    assert.match(stderr, /server noise/);
    assert.match(stderr, /500 req\/s, p99 4 ms/);
    assert.equal(read('bun-args'), 'run start\n');
    assert.equal(read('server-env'), '3000 production');
    assert.deepEqual(JSON.parse(read('autocannon')), { url: 'http://127.0.0.1:3000/', duration: 10, connections: 10 });
});

loadTest('load: measures a server that only listens on IPv6', async t => {
    const { code, stdout, stderr, read } = await load(t, SERVE, GOOD, '::1');
    assert.equal(code, 0, stderr);
    assert.deepEqual(JSON.parse(stdout), { files: null, findings: [] });
    assert.equal(JSON.parse(read('autocannon')).url, 'http://[::1]:3000/');
});

loadTest('load: warns when the server exits before listening', async t => {
    for (const code of [0, 3]) {
        const { stdout, read } = await load(t, `exit ${code}`);
        const { findings } = JSON.parse(stdout);
        assert.deepEqual(findings.map(f => [f.severity, f.rule]), [['warning', 'load-start-failed']]);
        assert.match(findings[0].message, new RegExp(`terminó con ${code};`));
        assert.throws(() => read('autocannon'), { code: 'ENOENT' });
    }
});

loadTest('load: warns about errors, bad answers and low throughput', async t => {
    const requests = (average, total) => ({ ...GOOD, requests: { average, total } });
    for (const [result, expected] of [
        [{ ...GOOD, non2xx: 7 }, ['load-non-2xx']],
        [{ ...GOOD, errors: 3 }, ['load-errors']],
        [requests(0, 0), ['load-errors', 'low-throughput']],
        [requests(99, 990), ['low-throughput']],
        [requests(100, 1000), []],
    ]) {
        const { stdout } = await load(t, SERVE, result);
        assert.deepEqual(rules(JSON.parse(stdout)), expected);
    }
});

loadTest('load: a failing tool is an error, and the server still stops', async t => {
    const { code, stdout, stderr } = await load(t, SERVE, null);
    assert.equal(code, 2);
    assert.equal(stdout, '');
    assert.match(stderr, /autocannon failed/);
});
