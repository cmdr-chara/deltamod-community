// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const os = require('os');
const path = require('path');
const { inspectSourceTree, copyDirectoryAtomic } = require('../node/storage/StagedCopy');

const roots = [];
function temporaryRoot() {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-copy-'));
    roots.push(root);
    return root;
}

afterEach(() => {
    while (roots.length) fs.rmSync(roots.pop(), { recursive: true, force: true });
});

it('copies a directory through staging and reports byte progress', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(path.join(source, 'nested'), { recursive: true });
    fs.writeFileSync(path.join(source, 'nested', 'data.win'), '1234567890');
    const progress = [];

    const result = await copyDirectoryAtomic({
        source,
        destination,
        onProgress: event => progress.push(event)
    });

    expect(result.totalBytes).toBe(10);
    expect(fs.readFileSync(path.join(destination, 'nested', 'data.win'), 'utf8')).toBe('1234567890');
    expect(progress.at(-1)).toMatchObject({ phase: 'commit', completed: 10, total: 10 });
    expect(fs.readdirSync(root).some(name => name.includes('.importing-'))).toBe(false);
});

it('fallback rejects operation IDs outside the native contract before touching the filesystem', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    fs.mkdirSync(source);
    await expect(copyDirectoryAtomic({
        source,
        destination: path.join(root, 'destination'),
        operationId: '../escape',
        sidecarPath: undefined
    })).rejects.toMatchObject({ code: 'INVALID_COPY_ARGUMENTS' });
    expect(fs.readdirSync(root)).toEqual(['source']);
});

it('fallback rejects retry and capacity arguments outside the native contract', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    fs.mkdirSync(source);
    await expect(copyDirectoryAtomic({
        source,
        destination: path.join(root, 'destination'),
        retries: 11,
        sidecarPath: undefined
    })).rejects.toMatchObject({ code: 'INVALID_COPY_ARGUMENTS' });
    await expect(copyDirectoryAtomic({
        source,
        destination: path.join(root, 'destination'),
        availableBytes: -1,
        sidecarPath: undefined
    })).rejects.toMatchObject({ code: 'INVALID_COPY_ARGUMENTS' });
    expect(fs.readdirSync(root)).toEqual(['source']);
});


it('fallback fails closed on a colliding staged file it did not create', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    const operationId = 'collision-test';
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, 'data.win'), 'data');
    const stagedTarget = path.join(root, '.destination.importing-collision-test', 'data.win');
    const originalOpen = fs.promises.open;
    let triggered = false;
    fs.promises.open = async (file, ...args) => {
        if (!triggered && path.resolve(String(file)) === stagedTarget && args[0] === 'wx') {
            triggered = true;
            fs.writeFileSync(stagedTarget, 'preexisting');
        }
        return originalOpen.call(fs.promises, file, ...args);
    };

    try {
        await expect(copyDirectoryAtomic({
            source,
            destination,
            operationId,
            retries: 1,
            sidecarPath: undefined
        })).rejects.toMatchObject({ code: 'COPY_FAILED' });
    } finally {
        fs.promises.open = originalOpen;
    }
    expect(triggered).toBe(true);
    expect(fs.existsSync(stagedTarget)).toBe(false);
    expect(fs.existsSync(destination)).toBe(false);
});

it('does not leave destination or staging data when cancelled', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, 'data.win'), 'data');
    const controller = new AbortController();
    controller.abort();

    await expect(copyDirectoryAtomic({
        source,
        destination,
        signal: controller.signal
    })).rejects.toMatchObject({ code: 'COPY_CANCELLED' });
    expect(fs.existsSync(destination)).toBe(false);
    expect(fs.readdirSync(root).some(name => name.includes('.importing-'))).toBe(false);
});

it('rejects linked source entries', async () => {
    if (process.platform === 'win32') return;
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    fs.mkdirSync(source);
    fs.symlinkSync(root, path.join(source, 'escape'));
    await expect(inspectSourceTree(source)).rejects.toMatchObject({ code: 'SOURCE_LINK_BLOCKED' });
});

it('rejects source names outside the native single-component contract', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, '%2e%2e'), 'data');
    await expect(inspectSourceTree(source)).rejects.toMatchObject({ code: 'SOURCE_ENTRY_UNSUPPORTED' });

    if (process.platform !== 'win32') {
        fs.rmSync(path.join(source, '%2e%2e'));
        fs.writeFileSync(path.join(source, 'bad\\name'), 'data');
        await expect(inspectSourceTree(source)).rejects.toMatchObject({ code: 'SOURCE_ENTRY_UNSUPPORTED' });
    }
});


it('fallback does not create staged directories through a preexisting symlink', async () => {
    if (process.platform === 'win32') return;
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const outside = path.join(root, 'outside');
    const destination = path.join(root, 'destination');
    const operationId = 'linked-directory';
    const staging = path.join(root, '.destination.importing-linked-directory');
    fs.mkdirSync(path.join(source, 'nested'), { recursive: true });
    fs.writeFileSync(path.join(source, 'nested', 'data.win'), 'data');
    fs.mkdirSync(outside);
    const originalMkdir = fs.promises.mkdir;
    let triggered = false;
    fs.promises.mkdir = async (target, ...args) => {
        const result = await originalMkdir.call(fs.promises, target, ...args);
        if (!triggered && path.resolve(String(target)) === staging) {
            triggered = true;
            fs.symlinkSync(outside, path.join(staging, 'nested'), 'dir');
        }
        return result;
    };

    try {
        await expect(copyDirectoryAtomic({
            source,
            destination,
            operationId,
            sidecarPath: undefined
        })).rejects.toMatchObject({ code: 'COPY_FAILED' });
    } finally {
        fs.promises.mkdir = originalMkdir;
    }
    expect(triggered).toBe(true);
    expect(fs.existsSync(path.join(outside, 'data.win'))).toBe(false);
    expect(fs.existsSync(destination)).toBe(false);
});

it('fallback detects replacement of a staged directory before copying into it', async () => {
    if (process.platform === 'win32') return;
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const outside = path.join(root, 'outside');
    const destination = path.join(root, 'destination');
    const operationId = 'replaced-directory';
    const staging = path.join(root, '.destination.importing-replaced-directory');
    const stagedNested = path.join(staging, 'nested');
    fs.mkdirSync(path.join(source, 'nested'), { recursive: true });
    fs.writeFileSync(path.join(source, 'nested', 'data.win'), 'data');
    fs.mkdirSync(outside);
    const originalMkdir = fs.promises.mkdir;
    let triggered = false;
    fs.promises.mkdir = async (target, ...args) => {
        const result = await originalMkdir.call(fs.promises, target, ...args);
        if (!triggered && path.resolve(String(target)) === stagedNested) {
            triggered = true;
            fs.renameSync(stagedNested, `${stagedNested}.hidden`);
            fs.symlinkSync(outside, stagedNested, 'dir');
        }
        return result;
    };

    try {
        await expect(copyDirectoryAtomic({
            source,
            destination,
            operationId,
            sidecarPath: undefined
        })).rejects.toMatchObject({ code: 'STAGING_COLLISION' });
    } finally {
        fs.promises.mkdir = originalMkdir;
    }
    expect(triggered).toBe(true);
    expect(fs.existsSync(path.join(outside, 'data.win'))).toBe(false);
    expect(fs.existsSync(destination)).toBe(false);
});

it('fallback rejects source mutation before publishing the destination', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(source);
    const target = path.join(source, 'data.win');
    fs.writeFileSync(target, 'data');
    let mutated = false;

    await expect(copyDirectoryAtomic({
        source,
        destination,
        sidecarPath: undefined,
        onProgress: event => {
            if (!mutated && event.phase === 'copy') {
                fs.appendFileSync(target, '-mutated');
                mutated = true;
            }
        }
    })).rejects.toMatchObject({ code: 'SOURCE_CHANGED' });
    expect(mutated).toBe(true);
    expect(fs.existsSync(destination)).toBe(false);
    expect(fs.readdirSync(root).some(name => name.includes('.importing-'))).toBe(false);
});

it('fallback rejects a source replaced before its copy descriptor opens', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(source);
    const target = path.join(source, 'data.win');
    fs.writeFileSync(target, 'data');
    const originalOpen = fs.promises.open;
    let triggered = false;
    fs.promises.open = async (file, ...args) => {
        if (!triggered && path.resolve(String(file)) === target) {
            triggered = true;
            fs.writeFileSync(target, 'mutated before open');
        }
        return originalOpen.call(fs.promises, file, ...args);
    };

    try {
        await expect(copyDirectoryAtomic({ source, destination, sidecarPath: undefined }))
            .rejects.toMatchObject({ code: 'SOURCE_CHANGED' });
    } finally {
        fs.promises.open = originalOpen;
    }
    expect(triggered).toBe(true);
    expect(fs.existsSync(destination)).toBe(false);
});

it('fallback preserves executable bits without importing permissive write bits', async () => {
    if (process.platform === 'win32') return;
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, 'run.sh'), '#!/bin/sh\n');
    fs.chmodSync(path.join(source, 'run.sh'), 0o777);

    await copyDirectoryAtomic({ source, destination, sidecarPath: undefined });
    const mode = fs.statSync(path.join(destination, 'run.sh')).mode & 0o777;
    expect(mode).toBe(0o711);
});

it('does not expose internal source snapshots in the fallback inventory API', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, 'data.win'), 'data');
    const inventory = await inspectSourceTree(source);
    expect(inventory.rootSnapshot).toBeUndefined();
    expect(inventory.entries[0].snapshot).toBeUndefined();
});

it('fails before copying when destination capacity is insufficient', async () => {
    const root = temporaryRoot();
    const source = path.join(root, 'source');
    const destination = path.join(root, 'destination');
    fs.mkdirSync(source);
    fs.writeFileSync(path.join(source, 'data.win'), 'game-data');

    await expect(copyDirectoryAtomic({
        source,
        destination,
        availableBytes: 1
    })).rejects.toMatchObject({
        code: 'INSUFFICIENT_SPACE',
        details: { availableBytes: 1 }
    });
    expect(fs.existsSync(destination)).toBe(false);
});
