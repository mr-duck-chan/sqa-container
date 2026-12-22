#!/usr/bin/env node
// Large production dependencies and packages installed in several versions, as SQA findings JSON.
const fs = require('node:fs');
const path = require('node:path');

// shortcut: one fixed limit for every package; make it configurable if projects disagree.
const HEAVY = 10 * 1024 * 1024;
const findings = [];
const done = () => console.log(JSON.stringify({ files: null, findings }));

if (!fs.existsSync('package.json') || !fs.existsSync('node_modules')) return done();
// JSON.parse rejects the BOM that some Windows editors add.
const read = file => fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, '');
const text = read('package.json');
const manifest = JSON.parse(text);
// From the section that lists the package: a script can have the same name.
const lineOf = name => {
    const section = Object.hasOwn(manifest.dependencies ?? {}, name) ? 'dependencies' : 'devDependencies';
    const at = text.indexOf(JSON.stringify(name) + ':', text.indexOf(`"${section}":`));
    return at < 0 ? null : text.slice(0, at).split('\n').length;
};
const warn = (name, rule, message) =>
    findings.push({ file: 'package.json', line: lineOf(name), column: null, severity: 'warning', rule, message });

function size(dir) {
    let total = 0;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) total += size(full);
        else if (entry.isFile()) total += fs.lstatSync(full).size;
    }
    return total;
}

for (const name of Object.keys(manifest.dependencies ?? {})) {
    const dir = path.join('node_modules', name);
    if (!fs.existsSync(dir)) continue;
    const bytes = size(dir);
    if (bytes > HEAVY)
        warn(name, 'heavy-dependency', `${name} ocupa ${(bytes / 1024 / 1024).toFixed(1)} MB en node_modules`);
}

// Every installed copy, including the ones nested under other packages or linked from them.
const versions = new Map();
const scanned = new Set();
// Follows links; false for a dangling one.
const isDirectory = file => fs.existsSync(file) && fs.statSync(file).isDirectory();
function scan(modules) {
    if (!isDirectory(modules)) return;
    const real = fs.realpathSync(modules);
    if (scanned.has(real)) return;
    scanned.add(real);
    for (const entry of fs.readdirSync(real)) {
        const full = path.join(real, entry);
        if (entry.startsWith('.') || !isDirectory(full)) continue;
        const links = entry.startsWith('@') ? fs.readdirSync(full).map(n => path.join(full, n)) : [full];
        for (const link of links.filter(isDirectory)) {
            const dir = fs.realpathSync(link);
            try {
                const { name, version } = JSON.parse(read(path.join(dir, 'package.json')));
                if (name && version) versions.set(name, (versions.get(name) ?? new Set()).add(version));
            } catch {}
            scan(path.join(dir, 'node_modules'));
            // In an isolated layout, the dependencies of a package are its siblings.
            const parent = path.dirname(dir);
            const siblings = path.basename(parent).startsWith('@') ? path.dirname(parent) : parent;
            if (path.basename(siblings) === 'node_modules') scan(siblings);
        }
    }
}
scan('node_modules');
// An isolated layout does not link the workspaces from the root.
// shortcut: Node 20 has no globSync, so it skips them; remove the check when SQA drops Node 20.
const members = manifest.workspaces?.packages ?? manifest.workspaces;
if (Array.isArray(members) && fs.globSync)
    for (const dir of fs.globSync(members)) scan(path.join(dir, 'node_modules'));
// Only packages the project lists; transitive duplicates are not its decision.
const listed = new Set(Object.keys({ ...manifest.dependencies, ...manifest.devDependencies }));
for (const [name, found] of versions)
    if (found.size > 1 && listed.has(name))
        warn(name, 'duplicate-dependency', `${name} instalado en ${found.size} versiones: ${[...found].sort().join(', ')}`);
done();
