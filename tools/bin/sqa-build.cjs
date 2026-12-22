#!/usr/bin/env node
// Run the project's `build` script. Its output goes to stderr; stdout only carries our JSON.
const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const findings = [];
const fail = (rule, message) =>
    findings.push({ file: 'package.json', line: null, column: null, severity: 'error', rule, message });

// Processes the kernel killed at the lab's memory limit; bundlers often hide it behind exit 1.
function oomKills() {
    try {
        return Number(/^oom_kill (\d+)/m.exec(fs.readFileSync('/sys/fs/cgroup/memory.events', 'utf8'))?.[1] ?? 0);
    } catch {
        return 0;
    }
}

if (fs.existsSync('package.json') && require(path.resolve('package.json')).scripts?.build) {
    const before = oomKills();
    const { status, signal, error } = spawnSync('bun', ['run', 'build'], {
        stdio: ['ignore', process.stderr, process.stderr],
    });
    if (error) throw error;
    if (status !== 0) {
        // 134 is how Node aborts when its own heap is full.
        if (oomKills() > before || status === 134 || signal === 'SIGABRT')
            fail('build-out-of-memory', '`bun run build` se quedó sin memoria en el laboratorio (límite de 2 GiB)');
        else
            fail('build-failed', `\`bun run build\` terminó con ${status ?? signal}; si falta una variable de entorno, añádela a \`.env.sqa\``);
    }
}
console.log(JSON.stringify({ files: null, findings }));
