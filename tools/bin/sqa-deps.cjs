#!/usr/bin/env node
// Large production dependencies and packages installed in several versions, as SQA findings JSON.
const fs = require('node:fs');
const path = require('node:path');

// shortcut: one fixed limit for every package; make it configurable if projects disagree.
const HEAVY = 10 * 1024 * 1024;
const findings = [];
const done = () => console.log(JSON.stringify({ files: null, findings }));

if (!fs.existsSync('package.json') || !fs.existsSync('node_modules')) return done();
const text = fs.readFileSync('package.json', 'utf8');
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

// Every installed copy, including the ones nested under other packages.
const versions = new Map();
function scan(modules) {
    if (!fs.existsSync(modules)) return;
    for (const entry of fs.readdirSync(modules, { withFileTypes: true })) {
        if (entry.name.startsWith('.') || !entry.isDirectory()) continue;
        const dirs = entry.name.startsWith('@')
            ? fs.readdirSync(path.join(modules, entry.name)).map(n => path.join(modules, entry.name, n))
            : [path.join(modules, entry.name)];
        for (const dir of dirs) {
            try {
                const { name, version } = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
                if (name && version) versions.set(name, (versions.get(name) ?? new Set()).add(version));
            } catch {}
            scan(path.join(dir, 'node_modules'));
        }
    }
}
scan('node_modules');
// Only packages the project lists; transitive duplicates are not its decision.
const listed = new Set(Object.keys({ ...manifest.dependencies, ...manifest.devDependencies }));
for (const [name, found] of versions)
    if (found.size > 1 && listed.has(name))
        warn(name, 'duplicate-dependency', `${name} instalado en ${found.size} versiones: ${[...found].sort().join(', ')}`);
done();
