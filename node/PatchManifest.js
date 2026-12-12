// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const fs = require('fs');
const path = require('path');
const TOML = require('js-toml');
const XML = require('xml-js');
const { resolveWithin, validateRelativePath } = require('./security/PathSecurity');

const MAX_STORE_ENTRIES = 10_000;
const MAX_MOD_ID_BYTES = 256;
const MAX_METADATA_BYTES = 1024 * 1024;
const MAX_VARIANT_BYTES = 4_096;
const MAX_MANIFEST_NODES = 50_000;
const MAX_SELECTED_MODS = 1_000;
const SUPPORTED_PATCH_TYPES = new Set(['override', 'copy', 'xdelta', 'g3mpatch', 'csx']);

function assertPatchRoot(directory, description) {
    let stat;
    try {
        stat = fs.lstatSync(directory);
    } catch {
        throw new Error(`${description} is unavailable.`);
    }
    if (!stat.isDirectory() || stat.isSymbolicLink()) {
        throw new Error(`${description} is unavailable.`);
    }
}

function assertNoLinkedPathComponents(root, candidate, description) {
    const normalized = validateRelativePath(candidate);
    let current = path.resolve(root);
    for (const segment of normalized.split(path.sep)) {
        current = path.join(current, segment);
        let stat;
        try {
            stat = fs.lstatSync(current);
        } catch (error) {
            if (error.code === 'ENOENT') break;
            throw error;
        }
        if (stat.isSymbolicLink()) {
            throw new Error(`${description} contains a link or reparse point.`);
        }
    }
}


function patchElements(document) {
    const output = [];
    const stack = [document];
    while (stack.length > 0) {
        const node = stack.pop();
        if (!node || typeof node !== 'object') continue;
        if (node.type === 'element' && node.name === 'patch') output.push(node);
        for (let index = (node.elements || []).length - 1; index >= 0; index -= 1) {
            stack.push(node.elements[index]);
        }
    }
    return output;
}

function xmlNodeCount(document) {
    let count = 0;
    const stack = [document];
    while (stack.length > 0) {
        const node = stack.pop();
        if (!node || typeof node !== 'object') continue;
        count += 1;
        if (count > MAX_MANIFEST_NODES) throw new Error('Patch manifest exceeds the node limit.');
        for (const child of node.elements || []) stack.push(child);
    }
    return count;
}


function compareFileSnapshot(stat, snapshot, description) {
    if (stat.dev !== snapshot.dev
        || stat.ino !== snapshot.ino
        || stat.size !== snapshot.size
        || stat.mtimeNs !== snapshot.mtimeNs
        || stat.nlink !== snapshot.nlink
        || stat.isFile() !== snapshot.regularFile) {
        throw new Error(`${description} changed while it was being read.`);
    }
}

function readBoundedRegularFile(root, relative, maxBytes, description) {
    const normalized = validateRelativePath(relative);
    if (normalized === '.') throw new Error(`${description} is not a regular file.`);
    assertNoLinkedPathComponents(root, normalized, description);
    const filePath = path.join(path.resolve(root), normalized);
    const before = snapshotPatchPlanPath(filePath);
    if (!before.regularFile) throw new Error(`${description} is not a regular file.`);
    if (before.nlink !== 1n) throw new Error(`${description} is a hardlink and cannot be read safely.`);
    if (before.size > BigInt(maxBytes)) throw new Error(`${description} exceeds the size limit.`);

    let fd;
    let bytesRead = 0;
    let buffer;
    try {
        fd = fs.openSync(filePath, 'r');
        compareFileSnapshot(fs.fstatSync(fd, { bigint: true }), before, description);
        buffer = Buffer.alloc(maxBytes + 1);
        while (bytesRead < maxBytes + 1) {
            const amount = fs.readSync(fd, buffer, bytesRead, maxBytes + 1 - bytesRead, bytesRead);
            if (amount === 0) break;
            bytesRead += amount;
        }
    } finally {
        if (fd !== undefined) fs.closeSync(fd);
    }
    if (bytesRead > maxBytes) throw new Error(`${description} exceeds the size limit.`);
    compareFileSnapshot(fs.lstatSync(filePath, { bigint: true }), before, description);
    if (BigInt(bytesRead) !== before.size) {
        throw new Error(`${description} changed while it was being read.`);
    }
    return new TextDecoder('utf8', { fatal: true }).decode(buffer.subarray(0, bytesRead));
}


function parsePatches(xml, modName) {
    let document;
    try {
        document = XML.xml2js(xml, { compact: false, trim: true });
    } catch (error) {
        throw new Error(`Mod "${modName}" has invalid modding.xml: ${error.message}`);
    }

    try {
        xmlNodeCount(document);
    } catch (error) {
        throw new Error(`Mod "${modName}" has invalid modding.xml: ${error.message}`);
    }

    return patchElements(document).map(element => {
        const attributes = element.attributes || {};
        const patch = {
            type: String(attributes.type || '').toLowerCase(),
            patch: String(attributes.patch || ''),
            to: String(attributes.to || ''),
            modName
        };
        if (!SUPPORTED_PATCH_TYPES.has(patch.type)) {
            throw new Error(`Mod "${modName}" uses unsupported patch type "${patch.type}".`);
        }
        if (!patch.patch || !patch.to) {
            throw new Error(`Mod "${modName}" has a patch without both "patch" and "to" paths.`);
        }
        return patch;
    });
}

function validateSelectedModIds(selectedIds) {
    if (!Array.isArray(selectedIds)) throw new Error('Selected mod IDs must be an array.');
    if (selectedIds.length > MAX_SELECTED_MODS) throw new Error('Selected mod list exceeds the supported limit.');
    for (const id of selectedIds) {
        if (typeof id !== 'string' || id.length === 0 || Buffer.byteLength(id, 'utf8') > MAX_MOD_ID_BYTES || /\p{Cc}/u.test(id)) {
            throw new Error('Selected mod ID is invalid.');
        }
    }
}

function readModIdentity(root) {
    try {
        return JSON.parse(readBoundedRegularFile(root, '__deltaID.json', MAX_METADATA_BYTES, 'Mod identity'));
    } catch {
        return null;
    }
}

function readModName(root, folder) {
    try {
        const metadata = TOML.load(readBoundedRegularFile(root, 'meta.toml', MAX_METADATA_BYTES, 'Mod metadata'));
        const name = metadata?.metadata?.name;
        return typeof name === 'string' && name
            && Buffer.byteLength(name, 'utf8') <= MAX_MOD_ID_BYTES && !/\p{Cc}/u.test(name)
            ? name
            : folder;
    } catch {
        return folder;
    }
}

function readModManifest(root, modName) {
    let variant = 'modding.xml';
    try {
        const marker = readBoundedRegularFile(root, '__variant', MAX_VARIANT_BYTES, 'Mod variant marker');
        if (marker.trimStart() !== marker) throw new Error('leading whitespace');
        variant = validateRelativePath(marker.trimEnd());
        if (variant === '.') throw new Error('empty variant');
    } catch (error) {
        if (error.code !== 'ENOENT' && !String(error.message).startsWith('Required path does not exist:')) {
            throw new Error(`Mod "${modName}" has invalid modding.xml.`);
        }
    }
    try {
        return readBoundedRegularFile(root, variant, MAX_METADATA_BYTES, 'Patch manifest');
    } catch (error) {
        if (error.code === 'ENOENT' || String(error.message).startsWith('Required path does not exist:')) {
            throw new Error(`Mod "${modName}" is missing its patch manifest.`);
        }
        throw new Error(`Mod "${modName}" has invalid modding.xml.`);
    }
}

function loadSelectedMods(modFolder, selectedIds) {
    validateSelectedModIds(selectedIds);
    const selected = new Set(selectedIds.map(String));
    if (selected.size === 0) return [];
    const rootsById = new Map();
    const entries = fs.readdirSync(modFolder);
    if (entries.length > MAX_STORE_ENTRIES) throw new Error('Mod store exceeds the supported entry limit.');

    for (const folder of entries) {
        let root;
        try {
            root = resolveWithin(modFolder, folder, { mustExist: true });
            if (!fs.lstatSync(root).isDirectory()) continue;
        } catch {
            continue;
        }
        const identity = readModIdentity(root);
        if (!identity?.uniqueId) continue;
        const id = String(identity.uniqueId);
        if (!selected.has(id)) continue;
        if (rootsById.has(id)) rootsById.set(id, null);
        else rootsById.set(id, { root, folder, id });
    }
    if (rootsById.size !== selected.size || [...rootsById.values()].some(value => value === null)) {
        throw new Error('Selected mod data is unavailable.');
    }

    const mods = [];
    const emitted = new Set();
    for (const id of selectedIds) {
        const key = String(id);
        if (emitted.has(key)) continue;
        emitted.add(key);
        const entry = rootsById.get(key);
        if (!entry) continue;
        const modName = readModName(entry.root, entry.folder);
        mods.push({
            root: entry.root,
            folder: entry.folder,
            name: modName,
            uuid: key,
            patches: parsePatches(readModManifest(entry.root, modName), modName)
        });
    }
    return mods;
}


function snapshotPatchPlanPath(filePath) {
    const stat = fs.lstatSync(filePath, { bigint: true });
    return {
        path: filePath,
        dev: stat.dev,
        ino: stat.ino,
        size: stat.size,
        mtimeNs: stat.mtimeNs,
        nlink: stat.nlink,
        regularFile: stat.isFile()
    };
}

function pushPatchPlanSnapshot(filePath, snapshots, snapshotted) {
    if (snapshotted.has(filePath)) return;
    snapshotted.add(filePath);
    snapshots.push(snapshotPatchPlanPath(filePath));
}

function verifyPatchPlanSnapshot(expected) {
    const stat = fs.lstatSync(expected.path, { bigint: true });
    if (stat.isSymbolicLink()
        || stat.dev !== expected.dev
        || stat.ino !== expected.ino
        || stat.size !== expected.size
        || stat.mtimeNs !== expected.mtimeNs
        || stat.nlink !== expected.nlink
        || stat.isFile() !== expected.regularFile
        || (stat.isFile() && stat.nlink > 1n)) {
        throw new Error('Patch plan paths changed during validation.');
    }
}


module.exports = {
    assertNoLinkedPathComponents,
    assertPatchRoot,
    loadSelectedMods,
    parsePatches,
    pushPatchPlanSnapshot,
    readBoundedRegularFile,
    snapshotPatchPlanPath,
    validateSelectedModIds,
    verifyPatchPlanSnapshot
};
