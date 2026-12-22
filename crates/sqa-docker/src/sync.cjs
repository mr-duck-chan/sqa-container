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
if (!fs.existsSync('live')) fs.mkdirSync('live');
if (!fs.lstatSync('live').isDirectory()) throw Error('Destino live inválido');

const changed = [];
files.forEach(([name, hash, executable, size], i) => {
    const path = target(name);
    const stat = statAt(path);
    if (stat?.isFile() && !previous.has(name)) throw Error('Archivo ajeno a SQA: ' + name);
    if (!stat?.isFile() || stat.size !== size || Boolean(stat.mode & 0o111) !== executable ||
        !createHash('sha256').update(fs.readFileSync(path)).digest().equals(Buffer.from(hash)))
        changed.push(i);
});
console.log(JSON.stringify(changed));

const removed = [...previous].filter(name => !current.has(name));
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
    if (changed.length || removed.length) {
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
console.log(removed.length);
