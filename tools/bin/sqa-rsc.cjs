#!/usr/bin/env node
// React Server Components boundaries: what each "use client" file pulls into the browser bundle.
const fs = require('node:fs');
const path = require('node:path');
const { builtinModules } = require('node:module');

// shortcut: regex scan, not a parser; strings or comments that look like imports can mislead it.
const HEAVY = 10 * 1024 * 1024;
const SKIP = new Set(['node_modules', 'dist', 'build', 'out', 'coverage']);
const SOURCE = /\.(?:[cm]?[jt]sx?)$/;
const DIRECTIVE = /^(?:\s|\/\/[^\n]*\n|\/\*[^*]*\*+(?:[^/*][^*]*\*+)*\/)*(['"])use client\1/;
const IMPORT = /(?:\bfrom\s*|\bimport\s*\(?\s*|\brequire\s*\(\s*)(['"])([^'"\n]+)\1/g;
// TypeScript erases these; a default import named `type` stays.
const TYPE_IMPORT = /\b(?:import|export)\s+type\s*(?:\{[^}]*\}|\*(?:\s*as\s+[\w$]+)?|\s[\w$]+\s)\s*from\s*(['"])[^'"\n]+\1/g;
// Hooks, event props, browser globals, context, class components and `ssr: false` are what actually need the client.
const CLIENT = /\buse[A-Z]\w*(?:<|\s*\()|\son[A-Z]\w*=|\b(?:window|document|localStorage|sessionStorage|navigator)\b|\bcreateContext\b|\bclass\b[^{;]*\bextends\s+(?:React\.)?(?:Pure)?Component\b|\bssr\s*:\s*false\b|^\s*export\s+(?:\*(?:\s*as\s+[\w$]+)?|\{[^}]*\})\s+from\b/m;
const builtins = new Set(builtinModules.flatMap(m => [m, `node:${m}`]));

const findings = [];
let files = 0;
const sizes = new Map();

function size(dir) {
    let total = 0;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) total += size(full);
        else if (entry.isFile()) total += fs.lstatSync(full).size;
    }
    return total;
}

function packageSize(spec) {
    const name = spec.split('/').slice(0, spec.startsWith('@') ? 2 : 1).join('/');
    if (!sizes.has(name)) {
        const dir = path.join('node_modules', name);
        sizes.set(name, fs.existsSync(dir) ? size(dir) : 0);
    }
    return [name, sizes.get(name)];
}

function check(file) {
    files++;
    const text = fs.readFileSync(file, 'utf8');
    if (!DIRECTIVE.test(text)) return;
    const add = (index, severity, rule, message) => {
        const before = text.slice(0, index).split('\n');
        findings.push({ file, line: before.length, column: before.at(-1).length + 1, severity, rule, message });
    };
    // Same length, so the positions of the other imports do not move.
    const code = text.replace(TYPE_IMPORT, m => ' '.repeat(m.length));
    for (const m of code.matchAll(IMPORT)) {
        const spec = m[2];
        if (spec === 'server-only' || builtins.has(spec))
            add(m.index, 'error', 'server-import-in-client', `componente cliente importa ${spec}, que solo funciona en el servidor`);
        else if (!spec.startsWith('.') && !spec.startsWith('/')) {
            const [name, bytes] = packageSize(spec);
            if (bytes > HEAVY)
                add(m.index, 'warning', 'heavy-client-import', `componente cliente importa ${name} (${(bytes / 1024 / 1024).toFixed(1)} MB en node_modules)`);
        }
    }
    if (!CLIENT.test(text))
        add(text.indexOf('use client'), 'warning', 'unneeded-use-client', '"use client" sin hooks, eventos ni APIs del navegador; podría ser un componente de servidor');
}

function walk(dir) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (entry.name.startsWith('.') || SKIP.has(entry.name)) continue;
        const full = dir === '.' ? entry.name : path.join(dir, entry.name);
        if (entry.isDirectory()) walk(full);
        else if (entry.isFile() && SOURCE.test(entry.name) && !entry.name.endsWith('.d.ts')) check(full);
    }
}

walk('.');
console.log(JSON.stringify({ files, findings }));
