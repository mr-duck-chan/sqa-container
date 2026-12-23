// Runs under flock in /workspace. Only Rust selects files from the host.
const fs = require('node:fs');
const { dirname } = require('node:path');
const { createHash } = require('node:crypto');

function read(size) {
    const buf = Buffer.allocUnsafe(size);
    for (let offset = 0; offset < size;) {
        const n = fs.readSync(0, buf, offset, size - offset);
        if (!n) throw Error('Transferencia incompleta');
        offset += n;
    }
    return buf;
}

function statAt(path) {
    try {
        return fs.lstatSync(path, { throwIfNoEntry: false });
    } catch (error) {
        // A tracked file may become a parent directory in this batch.
        if (error.code !== 'ENOTDIR') throw error;
    }
}

function target(name) {
    let path = 'live';
    for (const part of name.split('/')) {
        if (!part || part === '.' || part === '..') throw Error('Ruta inválida');
        path += '/' + part;
        if (statAt(path)?.isSymbolicLink())
            throw Error('Enlace en el destino: ' + path);
    }
    return path;
}

const files = JSON.parse(read(read(4).readUInt32BE()));
const index = '.sqa-live.json';
const previous = new Set(fs.existsSync(index) ? JSON.parse(fs.readFileSync(index)) : []);
const current = new Set(files.map(([name]) => name));
const removed = new Set([...previous].filter(name => !current.has(name)));
if (!fs.existsSync('live')) fs.mkdirSync('live');
if (!fs.lstatSync('live').isDirectory()) throw Error('Destino live inválido');
// A killed `start` leaves the bun.lock it wrote for `bun prune`, and the files it set aside here.
const own = '.sqa-lock';
if (fs.existsSync(own)) {
    // Deleted first, so the copy never writes through a link.
    for (const name of ['bun.lock', 'yarn.lock', ...fs.readdirSync(own)]) fs.rmSync('live/' + name, { force: true });
    fs.cpSync(own, 'live', { recursive: true });
    // Half a folder would pass for a whole one, so it goes in one step.
    const done = fs.mkdtempSync('.sqa-stage-');
    fs.renameSync(own, done + '/own');
    fs.rmSync(done, { recursive: true });
}

// First path at or under `name` that the removals of this sync would leave there.
function leftover(name) {
    const stat = statAt('live/' + name);
    if (!stat?.isDirectory()) return stat?.isFile() && removed.has(name) ? undefined : name;
    const entries = fs.readdirSync('live/' + name);
    // Removals only prune the folders that they empty themselves.
    if (!entries.length) return name;
    for (const entry of entries) {
        const found = leftover(name + '/' + entry);
        if (found) return found;
    }
}

// Every conflict must be found before the first change.
removed.forEach(target);
const changed = [];
files.forEach(([name, hash, executable, size], i) => {
    const path = target(name);
    const stat = statAt(path);
    let foreign = stat && (stat.isDirectory() || !previous.has(name)) && leftover(name);
    for (let dir = dirname(name); dir !== '.'; dir = dirname(dir)) {
        const parent = statAt('live/' + dir);
        if (parent && !parent.isDirectory()) foreign = leftover(dir);
    }
    if (foreign) throw Error('Archivo ajeno a SQA: ' + foreign);
    if (!stat?.isFile() || stat.size !== size || Boolean(stat.mode & 0o111) !== executable ||
        !createHash('sha256').update(fs.readFileSync(path)).digest().equals(Buffer.from(hash)))
        changed.push(i);
});
console.log(JSON.stringify(changed));

const stage = fs.mkdtempSync('.sqa-stage-');
try {
    for (const i of changed) {
        const [, , executable, size] = files[i];
        fs.writeFileSync(stage + '/' + i, read(size), { mode: executable ? 0o755 : 0o644 });
    }
    if (read(1)[0] !== 1) throw Error('Transferencia sin confirmar');
    for (const name of removed) {
        const path = target(name);
        // The lab may have deleted it or put a folder there.
        if (!statAt(path)?.isFile()) continue;
        fs.unlinkSync(path);
        for (let dir = dirname(path); dir !== 'live'; dir = dirname(dir)) {
            if (fs.readdirSync(dir).length) break;
            fs.rmdirSync(dir);
        }
    }
    if (changed.length || removed.size) {
        fs.writeFileSync(stage + '/index', JSON.stringify([...current]));
        fs.renameSync(stage + '/index', index);
    }
    for (const i of changed) {
        const path = target(files[i][0]);
        fs.mkdirSync(dirname(path), { recursive: true });
        fs.renameSync(stage + '/' + i, path);
    }
} finally {
    fs.rmSync(stage, { recursive: true, force: true });
}
console.log(removed.size);
