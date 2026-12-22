#!/usr/bin/env node
// Start the project with `bun run start` on PORT=3000 and load-test GET / with autocannon.
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { spawn } = require('node:child_process');

// shortcut: fixed port, route, duration and floor; read them from package.json if projects need others.
const PORT = 3000;
const DURATION = 10;
const MIN_RPS = 100;
const STARTUP_MS = 60_000;
const TOOLS = process.env.SQA_TOOLS ?? '/opt/sqa/node_modules';

const findings = [];
const done = () => console.log(JSON.stringify({ files: null, findings }));
const warn = (rule, message) =>
    findings.push({ file: 'package.json', line: null, column: null, severity: 'warning', rule, message });
const connects = host =>
    new Promise(resolve => {
        const socket = net.connect(PORT, host);
        socket.once('connect', () => (socket.destroy(), resolve(true)));
        socket.once('error', () => resolve(false));
    });
// The loopback host that answers on PORT, as written in a URL: `localhost` may be either address.
const listening = async () => ((await connects('127.0.0.1')) ? '127.0.0.1' : (await connects('::1')) ? '[::1]' : null);
const sleep = ms => new Promise(r => setTimeout(r, ms));

async function main() {
    if (!fs.existsSync('package.json')) return done();
    if (!require(path.resolve('package.json')).scripts?.start) return done();
    // Something else on the port would be measured instead of the project.
    if (await listening()) {
        warn('load-port-busy', `el puerto ${PORT} ya está en uso; no se midió el rendimiento`);
        return done();
    }
    // Own process group, so the script's children die with it. stdout carries only our JSON.
    const server = spawn('bun', ['run', 'start'], {
        detached: true,
        stdio: ['ignore', process.stderr, process.stderr],
        env: { ...process.env, PORT: String(PORT), NODE_ENV: 'production' },
    });
    let exited = null;
    server.on('exit', code => (exited = code ?? 'señal'));
    try {
        const deadline = Date.now() + STARTUP_MS;
        let host;
        while (!(host = await listening())) {
            if (exited !== null || Date.now() > deadline) {
                const why = exited !== null ? `terminó con ${exited}` : `no escuchó en ${STARTUP_MS / 1000} s`;
                warn('load-start-failed', `\`bun run start\` con PORT=${PORT} ${why}; ¿falta compilar o alguna variable en \`.env.sqa\`?`);
                return done();
            }
            await sleep(250);
        }
        const autocannon = require(`${TOOLS}/autocannon`);
        const r = await autocannon({ url: `http://${host}:${PORT}/`, duration: DURATION, connections: 10 });
        const rps = Math.round(r.requests.average);
        console.error(`sqa-load: GET / ${rps} req/s, p99 ${r.latency.p99} ms, ${r.non2xx} no 2xx, ${r.errors} errores`);
        if (r.requests.total === 0 || r.errors > 0)
            warn('load-errors', `GET / falló ${r.errors} veces y completó ${r.requests.total} peticiones en ${DURATION} s`);
        if (r.non2xx > 0) warn('load-non-2xx', `GET / devolvió ${r.non2xx} respuestas fuera de 2xx`);
        if (rps < MIN_RPS) warn('low-throughput', `GET / sirve ${rps} req/s (mínimo ${MIN_RPS}), p99 ${r.latency.p99} ms`);
        done();
    } finally {
        try {
            process.kill(-server.pid, 'SIGKILL');
        } catch {}
    }
}

main().catch(e => {
    console.error(e);
    process.exit(2);
});
