const fs = require('fs');
const path = require('path');
const os = require('os');
const crypto = require('crypto');
const { spawn, spawnSync } = require('child_process');
const TOML = require('js-toml');
const XML = require('xml-js');
const console = require('./Console');
const { isWithin, resolveWithin, validateRelativePath } = require('./security/PathSecurity');
const { validatePatchPlanNative } = require('./security/NativePatchPlanValidation');
const { invoke: invokePatchTransaction, invokeSync: invokePatchTransactionSync } = require('./security/NativePatchTransaction');
const { readJsonSync } = require('./storage/AtomicStore');

const PATCHER_LAYOUTS = Object.freeze({
    'win32-x64': ['win-x64', 'G3MTool.exe'],
    'linux-x64': ['linux-x64', 'G3MTool'],
    'darwin-x64': ['mac-x64', 'G3MTool'],
    'darwin-arm64': ['mac-arm64', 'G3MTool']
});
const JOURNAL_NAME = '.deltamod-community-patch-journal.json';
const BACKUP_DIRECTORY_NAME = '.deltamod-community-patch-backups';
const SUPPORTED_PATCH_TYPES = new Set(['override', 'copy', 'xdelta', 'g3mpatch', 'csx']);
const GAME_DATA_FILE_NAMES = new Set(['data.win', 'game.ios', 'game.unx', 'game.droid']);
const MAX_SELECTED_MODS = 1_000;
const MAX_STORE_ENTRIES = 10_000;
const MAX_MOD_ID_BYTES = 256;
const MAX_METADATA_BYTES = 1024 * 1024;
const MAX_VARIANT_BYTES = 4_096;
const MAX_MANIFEST_NODES = 50_000;
const MAX_PLAN_PATCHES = 10_000;
const MAX_PLAN_STRING_BYTES = 32_768;
const MAX_STAGED_ARTIFACT_BYTES = 8n * 1024n * 1024n * 1024n;
const MAX_STAGED_TOTAL_BYTES = 32n * 1024n * 1024n * 1024n;
const MAX_TRANSACTION_OPERATIONS = 10_000;
const MAX_TRANSACTION_STRING_BYTES = 32_768;
const MAX_SCRIPT_RESOURCE_ENTRIES = 50_000;
const MAX_SCRIPT_RESOURCE_DEPTH = 32;
const MAX_SCRIPT_RESOURCE_PATH_BYTES = 32_768;
const MAX_TOOL_OUTPUT_BYTES = 1024 * 1024;
const MAX_FULL_LOG_BYTES = 4 * 1024 * 1024;
const FULL_LOG_TRUNCATED_NOTICE = '\n[Patch diagnostics truncated]\n';
const JOURNAL_KEYS = new Set(['schemaVersion', 'transactionId', 'state', 'startedAt', 'completedAt', 'operations']);
const JOURNAL_OPERATION_KEYS = new Set(['type', 'target', 'backup', 'state']);
const UNDERTALE_MOD_CLI_LAYOUTS = Object.freeze({
    'win32-x64': ['win-x64', 'UndertaleModCli.exe'],
    'linux-x64': ['linux-x64', 'UndertaleModCli'],
    'darwin-x64': ['mac-x64', 'UndertaleModCli']
});
const G3MTOOL_EXECUTABLE_SHA256 = Object.freeze({
    'win32-x64': 'a3955ac19512c7d6bb98ea81525023bb96d8250cab7cee79eb10a2b5ec5a84f4',
    'linux-x64': '97560ae104496f064dd10972be7ca4265a3e800789c0acc9c6453607953a9f0b',
    'darwin-x64': 'd848feedd6b3b29c15f2746adc00dd824790670dc4f01aab8c1682feb3fc60c1',
    'darwin-arm64': 'd9f7077a4cf1d10a9ffe90ced5f84f1e00c4b1d40b6f25d9428c764b5058d80b'
});
const UNDERTALE_MOD_CLI_PINNED_ARTIFACTS = Object.freeze({
    'win32-x64': Object.freeze({
        executableSha256: '6baf2ac5a3916b72f9c1db0d98e7e3b88a69dea15198e87e893074d3d9b8f276',
        treeFileCount: 359,
        treeSha256: 'f63cb318bb9d006739627343dfc4b4cce3b9560413d3aa4483dcec667196cbab',
        packageTreeFileCount: 358,
        packageTreeSha256: '43bc26663d790269ceb2cb3c81bdea67f4b74362d9531826802e5094126374e2'
    }),
    'linux-x64': Object.freeze({
        executableSha256: '255b38e95c74c9136a00bcf1f4c470ef1898eadcdfc340d092b682e58b0d22b1',
        treeFileCount: 359,
        treeSha256: 'a15bf070f3abee36f674bed0b4a3403dbf1df010da2571429a04e47cc538cbf2',
        packageTreeFileCount: 358,
        packageTreeSha256: 'd3fa0d5a259b4ea39029171e4c41f1ea540742f4ded3f93d477b5b1afca6bad4'
    }),
    'darwin-x64': Object.freeze({
        executableSha256: '339bc9714cca09936e27a4ea73853c520487b0f2e2da3918efd8f6aef50e2890',
        treeFileCount: 379,
        treeSha256: 'e77c8af8cca9f12c43b85185c38b92b06c94976a18516af597a071aea8858adf',
        packageTreeFileCount: 378,
        packageTreeSha256: '3070e37536080fb3115d4da536f05c0a2414e05a4aadf3a116fbaffead7ac421'
    })
});
const activePatchers = new Set();

function patcherPathFor(platform = process.platform, arch = process.arch) {
    const layout = PATCHER_LAYOUTS[`${platform}-${arch}`];
    if (!layout) {
        throw new Error(`G3MTool is not packaged for ${platform}-${arch}.`);
    }
    return path.join(__dirname, '..', 'tools', 'g3mtool', ...layout);
}

function undertaleModCliPathFor(platform = process.platform, arch = process.arch) {
    const layout = UNDERTALE_MOD_CLI_LAYOUTS[`${platform}-${arch}`];
    if (!layout) {
        throw new Error(`UndertaleModCli is not packaged for ${platform}-${arch}.`);
    }
    return path.join(__dirname, '..', 'tools', 'undertale-mod-tool', ...layout);
}

function assertCsxPlatformSupported(plan, platform = process.platform, arch = process.arch) {
    if (plan.scripts.length > 0) undertaleModCliPathFor(platform, arch);
}

function pinnedTarget(mapping, kind, platform, arch) {
    const key = `${platform}-${arch}`;
    const artifact = mapping[key];
    if (!artifact) throw new Error(`${kind} is not packaged for ${key}.`);
    return artifact;
}

function shouldVerifyToolIntegrity(options = {}) {
    return !options.spawnImpl || options.verifyToolIntegrity === true;
}

function verifyG3MToolExecutable(executable, platform = process.platform, arch = process.arch) {
    const expected = pinnedTarget(G3MTOOL_EXECUTABLE_SHA256, 'G3MTool', platform, arch);
    if (sha256File(executable) !== expected) {
        throw new Error('G3MTool executable does not match the pinned release checksum.');
    }
    return expected;
}

function toolTreeDigest(directory) {
    const root = fs.lstatSync(directory);
    if (!root.isDirectory() || root.isSymbolicLink()) {
        throw new Error('UndertaleModCli installation root is not a non-linked directory.');
    }
    const entries = inspectScriptResourceTree(directory)
        .filter(entry => entry.type === 'file')
        .map(entry => {
            const stat = fs.lstatSync(entry.absolute);
            return `${entry.relative}\0${stat.size}\0${sha256File(entry.absolute)}\n`;
        });
    return {
        fileCount: entries.length,
        sha256: crypto.createHash('sha256').update(entries.join('')).digest('hex')
    };
}

function verifyUndertaleModCliInstallation(executable, platform = process.platform, arch = process.arch) {
    const artifact = pinnedTarget(UNDERTALE_MOD_CLI_PINNED_ARTIFACTS, 'UndertaleModCli', platform, arch);
    if (sha256File(executable) !== artifact.executableSha256) {
        throw new Error('UndertaleModCli executable does not match the pinned release checksum.');
    }
    const tree = toolTreeDigest(path.dirname(executable));
    const matchesFull = tree.fileCount === artifact.treeFileCount && tree.sha256 === artifact.treeSha256;
    const matchesPackage = tree.fileCount === artifact.packageTreeFileCount && tree.sha256 === artifact.packageTreeSha256;
    if (!matchesFull && !matchesPackage) {
        throw new Error('UndertaleModCli installation tree does not match the pinned release.');
    }
}

function assertCsxRuntimeAvailable(plan, options = {}) {
    if (plan.scripts.length === 0) return;
    assertCsxPlatformSupported(plan, options.platform || process.platform, options.arch || process.arch);
    const executable = options.undertaleModCliPath || undertaleModCliPathFor(
        options.platform || process.platform,
        options.arch || process.arch
    );
    if (!fs.existsSync(executable)) throw new Error('UndertaleModCli is missing from the tools directory.');
    assertPatchFile(executable, 'UndertaleModCli executable');
    if (shouldVerifyToolIntegrity(options)) verifyUndertaleModCliInstallation(executable);
}

function assertPatchFile(filePath, description) {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink()) {
        throw new Error(`${description} is not a regular file.`);
    }
    if (stat.nlink > 1) {
        throw new Error(`${description} is a hardlink and cannot be patched safely.`);
    }
}

function verifyPatchSourceHash(patch) {
    if (sha256File(patch.source) !== patch.sourceHash) {
        throw new Error(`Patch source "${patch.patch}" changed after it was approved.`);
    }
}

function patchOutputSize(filePath, description) {
    assertPatchFile(filePath, description);
    const size = fs.lstatSync(filePath, { bigint: true }).size;
    if (size > MAX_STAGED_ARTIFACT_BYTES) {
        throw new Error(`${description} exceeds the supported artifact size limit.`);
    }
    return size;
}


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

function createDirectoriesWithin(root, candidate, description) {
    const normalized = validateRelativePath(candidate);
    if (normalized === '.') return;
    const rootPath = path.resolve(root);
    const realRoot = fs.realpathSync.native(rootPath);
    let current = rootPath;
    for (const segment of normalized.split(path.sep)) {
        current = path.join(current, segment);
        let stat;
        try {
            stat = fs.lstatSync(current);
        } catch (error) {
            if (error.code !== 'ENOENT') throw error;
            try {
                fs.mkdirSync(current);
            } catch (mkdirError) {
                if (mkdirError.code !== 'EEXIST') throw mkdirError;
            }
            stat = fs.lstatSync(current);
        }
        if (!stat.isDirectory() || stat.isSymbolicLink()) {
            throw new Error(`${description} contains a link or reparse point.`);
        }
        const realCurrent = fs.realpathSync.native(current);
        if (!isWithin(realRoot, realCurrent, true)) {
            throw new Error(`${description} escapes its root through a link or reparse point.`);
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

function mergeTargetRequiresReference(originalTarget, mappedTarget) {
    return path.basename(originalTarget).toLowerCase() !== path.basename(mappedTarget).toLowerCase();
}

function resolveMergeBase(group, options, snapshots, snapshotted) {
    const first = group.patches[0];
    const originalRelative = validateRelativePath(first.to);
    if (!mergeTargetRequiresReference(originalRelative, group.relativeTarget)) {
        return { kind: 'native' };
    }

    if (options.referenceRoot) {
        const referenceRoot = path.resolve(options.referenceRoot);
        assertPatchRoot(referenceRoot, 'The Windows reference directory');
        assertNoLinkedPathComponents(referenceRoot, originalRelative, 'Windows reference path');
        const reference = resolveWithin(referenceRoot, originalRelative);
        if (fs.existsSync(reference)) {
            assertPatchFile(reference, `Windows reference "${first.to}"`);
            pushPatchPlanSnapshot(reference, snapshots, snapshotted);
            return {
                kind: 'reference',
                root: referenceRoot,
                relative: originalRelative,
                path: reference,
                hash: sha256File(reference)
            };
        }
    }

    if (group.patches.every(patch => patch.type === 'g3mpatch')) return { kind: 'native-fallback' };
    throw new Error(`Windows reference data file for "${first.to}" is unavailable.`);
}

function verifyReferenceBase(base) {
    assertPatchRoot(base.root, 'The Windows reference directory');
    assertNoLinkedPathComponents(base.root, base.relative, 'Windows reference path');
    assertPatchFile(base.path, 'Windows reference data file');
    if (sha256File(base.path) !== base.hash) {
        throw new Error('Windows reference data file changed after it was approved.');
    }
}

function buildPatchPlan(gamePath, modFolder, selectedIds, options = {}) {
    const gameRoot = path.resolve(gamePath);
    const modRoot = path.resolve(modFolder);
    assertPatchRoot(gameRoot, 'The current game directory');
    assertPatchRoot(modRoot, 'The community mod store');
    const mods = loadSelectedMods(modRoot, selectedIds);
    const mapTarget = typeof options.mapPatchTarget === 'function'
        ? options.mapPatchTarget
        : value => value;
    const direct = [];
    const merged = new Map();
    const scripts = new Map();
    const targetOwners = new Map();
    const candidates = [];
    const snapshots = [];
    const snapshotted = new Set();
    let remainingPatchBytes = MAX_STAGED_TOTAL_BYTES;
    pushPatchPlanSnapshot(gameRoot, snapshots, snapshotted);

    for (const mod of mods) {
        for (const patch of mod.patches) {
            const source = resolveWithin(mod.root, patch.patch, { mustExist: true });
            const mappedTarget = mapTarget(patch.to);
            const target = resolveWithin(gameRoot, mappedTarget);
            assertNoLinkedPathComponents(mod.root, patch.patch, 'Patch source path');
            assertNoLinkedPathComponents(gameRoot, mappedTarget, 'Patch target path');
            pushPatchPlanSnapshot(mod.root, snapshots, snapshotted);
            pushPatchPlanSnapshot(source, snapshots, snapshotted);
            if (fs.existsSync(target)) pushPatchPlanSnapshot(target, snapshots, snapshotted);
            const candidate = {
                type: patch.type,
                patch: patch.patch,
                to: patch.to,
                mappedTarget,
                modName: mod.name,
                modId: mod.uuid,
                modRoot: mod.root
            };
            if (candidates.length >= MAX_PLAN_PATCHES || Object.values(candidate).some(value => (
                typeof value !== 'string' || !value || Buffer.byteLength(value) > MAX_PLAN_STRING_BYTES || value.includes('\0')
            ))) {
                throw new Error('Patch plan exceeds the supported protocol limits.');
            }
            candidates.push(candidate);
            const targetKey = process.platform === 'win32' ? target.toLowerCase() : target;
            assertPatchFile(source, `Patch source "${patch.patch}"`);
            const sourceSize = fs.lstatSync(source, { bigint: true }).size;
            if (sourceSize > MAX_STAGED_ARTIFACT_BYTES || sourceSize > remainingPatchBytes) {
                throw new Error('Patch plan exceeds the supported artifact size limits.');
            }
            remainingPatchBytes -= sourceSize;
            const sourceHash = sha256File(source);
            if (fs.existsSync(target)) assertPatchFile(target, `Patch target "${patch.to}"`);

            if (patch.type === 'csx') {
                if (path.extname(source).toLowerCase() !== '.csx') {
                    throw new Error(`CSX patch "${patch.patch}" from "${mod.name}" must use the .csx extension.`);
                }
                if (!GAME_DATA_FILE_NAMES.has(path.basename(target).toLowerCase())) {
                    throw new Error(`CSX patch from "${mod.name}" must target a supported GameMaker data file.`);
                }
                if (!fs.existsSync(target)) {
                    throw new Error(`CSX target "${patch.to}" required by "${mod.name}" does not exist.`);
                }
                if (targetOwners.has(targetKey) || merged.has(targetKey)) {
                    throw new Error(`Patch conflict: "${patch.to}" has both CSX and non-CSX patches.`);
                }
                if (!scripts.has(targetKey)) {
                    scripts.set(targetKey, { target, relativeTarget: mappedTarget, patches: [] });
                }
                scripts.get(targetKey).patches.push({
                    ...patch,
                    source,
                    sourceHash,
                    modRoot: mod.root,
                    modTreeHash: treeSha256(mod.root),
                    relativeSource: path.relative(mod.root, source),
                    modId: mod.uuid
                });
                continue;
            }

            if (patch.type === 'override' || patch.type === 'copy') {
                if (targetOwners.has(targetKey)) {
                    throw new Error(`Patch conflict: "${patch.to}" is modified by both "${targetOwners.get(targetKey)}" and "${mod.name}".`);
                }
                if (merged.has(targetKey) || scripts.has(targetKey)) {
                    throw new Error(`Patch conflict: "${patch.to}" has both direct and non-direct patches.`);
                }
                targetOwners.set(targetKey, mod.name);
                direct.push({ ...patch, source, sourceHash, target, mappedTarget, modId: mod.uuid });
                continue;
            }

            if (targetOwners.has(targetKey) || scripts.has(targetKey)) {
                throw new Error(`Patch conflict: "${patch.to}" has both direct and merge patches.`);
            }
            if (!fs.existsSync(target)) {
                throw new Error(`Merge target "${patch.to}" required by "${mod.name}" does not exist.`);
            }
            if (!merged.has(targetKey)) {
                merged.set(targetKey, { target, relativeTarget: mappedTarget, patches: [] });
            }
            merged.get(targetKey).patches.push({ ...patch, source, sourceHash, modId: mod.uuid });
        }
    }

    const mergedGroups = [...merged.values()];
    for (const group of mergedGroups) {
        group.base = resolveMergeBase(group, options, snapshots, snapshotted);
    }
    const plan = {
        mods,
        direct,
        merged: mergedGroups,
        scripts: [...scripts.values()],
        operationCount: direct.length + merged.size + scripts.size
    };
    Object.defineProperty(plan, '_fallbackSnapshots', {
        value: snapshots,
        enumerable: false
    });
    Object.defineProperty(plan, '_nativeValidationRequest', {
        value: {
            schemaVersion: 1,
            gameRoot,
            platform: process.platform === 'win32' ? 'win32' : process.platform === 'darwin' ? 'darwin' : 'linux',
            patches: candidates
        },
        enumerable: false
    });
    return plan;
}

function validatePatchPlanFallback(plan) {
    if (!plan || !Array.isArray(plan.direct) || !Array.isArray(plan.merged)
        || !Array.isArray(plan.scripts) || !Number.isSafeInteger(plan.operationCount)
        || plan.operationCount < 0) {
        throw new Error('Patch plan is invalid.');
    }
    for (const snapshot of plan._fallbackSnapshots || []) verifyPatchPlanSnapshot(snapshot);
    return { operationCount: plan.operationCount };
}

async function approvePatchPlan(plan, options = {}) {
    const request = plan?._nativeValidationRequest;
    if (!request) return validatePatchPlanFallback(plan);
    const validation = (options.validatePatchPlanNative || validatePatchPlanNative)(request, {
        sidecarPath: options.patchPlanWorkerPath,
        signal: options.signal
    });
    if (validation === null) return validatePatchPlanFallback(plan);
    const approval = await validation;
    if (approval.operationCount !== plan.operationCount || approval.patchCount !== request.patches.length) {
        const error = new Error('Native patch-plan validation returned counts that do not match the candidate plan.');
        error.code = 'PATCH_PLAN_NATIVE_FAILED';
        throw error;
    }
    return approval;
}

function recheckPlanFiles(plan) {
    for (const patch of plan.direct) {
        assertPatchFile(patch.source, `Patch source "${patch.patch}"`);
        verifyPatchSourceHash(patch);
        if (fs.existsSync(patch.target)) assertPatchFile(patch.target, `Patch target "${patch.to}"`);
    }
    for (const group of [...plan.merged, ...plan.scripts]) {
        assertPatchFile(group.target, `Patch target "${group.relativeTarget}"`);
        for (const patch of group.patches) {
            assertPatchFile(patch.source, `Patch source "${patch.patch}"`);
            verifyPatchSourceHash(patch);
        }
    }
}

function inspectScriptResourceTree(directory) {
    const entries = [];
    let remainingBytes = Number(MAX_STAGED_TOTAL_BYTES);
    const visit = (current, relative = '', depth = 0) => {
        if (depth > MAX_SCRIPT_RESOURCE_DEPTH) {
            throw new Error(`Script resources exceed the nesting limit: ${relative || '.'}`);
        }
        for (const entry of fs.readdirSync(current, { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0)) {
            if (entries.length >= MAX_SCRIPT_RESOURCE_ENTRIES) {
                throw new Error('Script resources exceed the supported entry limit.');
            }
            const absolute = path.join(current, entry.name);
            const childRelative = path.posix.join(relative, entry.name);
            if (Buffer.byteLength(childRelative, 'utf8') > MAX_SCRIPT_RESOURCE_PATH_BYTES || childRelative.includes('\0')) {
                throw new Error(`Script resource path exceeds the supported limit: ${childRelative}`);
            }
            const stat = fs.lstatSync(absolute);
            if (stat.isSymbolicLink()) throw new Error(`Script resources contain a symbolic link: ${childRelative}`);
            if (stat.isDirectory()) {
                entries.push({ type: 'directory', absolute, relative: childRelative });
                visit(absolute, childRelative, depth + 1);
            } else if (stat.isFile()) {
                if (stat.nlink !== 1) throw new Error(`Script resources contain a hardlink: ${childRelative}`);
                if (stat.size > remainingBytes) {
                    throw new Error('Script resources exceed the supported total size limit.');
                }
                remainingBytes -= stat.size;
                entries.push({ type: 'file', absolute, relative: childRelative });
            } else {
                throw new Error(`Script resources contain an unsupported file: ${childRelative}`);
            }
        }
    };
    visit(directory);
    return entries;
}

function treeSha256(directory) {
    const entries = inspectScriptResourceTree(directory)
        .filter(entry => entry.type === 'file')
        .map(entry => `${entry.relative}\0${sha256File(entry.absolute)}\n`);
    return crypto.createHash('sha256').update(entries.join('')).digest('hex');
}

function copyTreeSnapshot(source, destination) {
    fs.mkdirSync(destination, { recursive: true });
    for (const entry of inspectScriptResourceTree(source)) {
        const target = path.join(destination, ...entry.relative.split('/'));
        if (entry.type === 'directory') {
            fs.mkdirSync(target, { recursive: true });
            continue;
        }
        const stat = fs.lstatSync(entry.absolute);
        if (!stat.isFile() || stat.isSymbolicLink() || stat.nlink !== 1) {
            throw new Error(`Script resource changed while it was being staged: ${entry.relative}`);
        }
        copyPatchFileExclusive(entry.absolute, target, `Script resource "${entry.relative}"`);
    }
}

function hashedFileMetadataChanged(before, after) {
    return before.size !== after.size
        || before.mtimeNs !== after.mtimeNs
        || before.dev !== after.dev
        || before.ino !== after.ino;
}

function assertHashableFileMetadata(stat, filePath) {
    if (!stat.isFile() || stat.isSymbolicLink() || stat.nlink !== 1n) {
        throw new Error(`File cannot be hashed safely: ${filePath}`);
    }
}

function sha256File(filePath) {
    const pathBefore = fs.lstatSync(filePath, { bigint: true });
    assertHashableFileMetadata(pathBefore, filePath);
    const descriptor = fs.openSync(filePath, 'r');
    try {
        const openedBefore = fs.fstatSync(descriptor, { bigint: true });
        assertHashableFileMetadata(openedBefore, filePath);
        if (hashedFileMetadataChanged(pathBefore, openedBefore)) {
            throw new Error(`File changed before it could be hashed: ${filePath}`);
        }
        const hasher = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        for (;;) {
            const bytesRead = fs.readSync(descriptor, buffer, 0, buffer.length, null);
            if (bytesRead === 0) break;
            hasher.update(buffer.subarray(0, bytesRead));
        }
        const openedAfter = fs.fstatSync(descriptor, { bigint: true });
        const pathAfter = fs.lstatSync(filePath, { bigint: true });
        assertHashableFileMetadata(openedAfter, filePath);
        assertHashableFileMetadata(pathAfter, filePath);
        if (hashedFileMetadataChanged(openedBefore, openedAfter)
            || hashedFileMetadataChanged(openedAfter, pathAfter)) {
            throw new Error(`File changed while it was being hashed: ${filePath}`);
        }
        return hasher.digest('hex');
    } finally {
        fs.closeSync(descriptor);
    }
}

function journalObjectExists(filePath) {
    return lstatOrNull(filePath) !== null;
}

function journalPrimaryPath(gamePath) {
    return path.join(gamePath, JOURNAL_NAME);
}

function syncParentDirectorySync(filePath) {
    if (process.platform === 'win32') return;
    const descriptor = fs.openSync(path.dirname(filePath), 'r');
    try {
        fs.fsyncSync(descriptor);
    } finally {
        fs.closeSync(descriptor);
    }
}

function regularJournalFile(filePath) {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink() || (process.platform !== 'win32' && stat.nlink !== 1)) {
        throw new Error('The patch recovery journal is invalid; no game files were changed.');
    }
}

function writeJournalSync(filePath, journal) {
    const bytes = `${JSON.stringify(journal, null, 2)}\n`;
    const temporary = `${filePath}.tmp`;
    const backup = `${filePath}.bak`;
    fs.mkdirSync(path.dirname(filePath), { recursive: true });

    let descriptor = fs.openSync(temporary, 'wx', 0o600);
    try {
        fs.writeFileSync(descriptor, bytes, 'utf8');
        fs.fsyncSync(descriptor);
    } finally {
        fs.closeSync(descriptor);
    }

    if (!journalObjectExists(filePath) && journalObjectExists(backup)) {
        regularJournalFile(backup);
        fs.renameSync(backup, filePath);
        syncParentDirectorySync(filePath);
    }

    if (!journalObjectExists(filePath)) {
        fs.renameSync(temporary, filePath);
        try {
            syncParentDirectorySync(filePath);
        } catch (error) {
            fs.rmSync(filePath, { force: true });
            fs.rmSync(temporary, { force: true });
            throw error;
        }
        return;
    }

    regularJournalFile(filePath);
    fs.rmSync(backup, { force: true });
    fs.renameSync(filePath, backup);
    try {
        syncParentDirectorySync(filePath);
    } catch (error) {
        try { fs.renameSync(backup, filePath); } catch {}
        fs.rmSync(temporary, { force: true });
        throw error;
    }
    try {
        fs.renameSync(temporary, filePath);
    } catch (error) {
        try { fs.renameSync(backup, filePath); } catch {}
        fs.rmSync(temporary, { force: true });
        throw error;
    }

    try {
        syncParentDirectorySync(filePath);
        fs.rmSync(backup, { force: true });
        syncParentDirectorySync(filePath);
    } catch {}
}

function loadJournal(gamePath) {
    const filePath = journalPrimaryPath(gamePath);
    const backup = `${filePath}.bak`;
    if (!journalObjectExists(filePath)) {
        if (!journalObjectExists(backup)) return undefined;
        regularJournalFile(backup);
        fs.renameSync(backup, filePath);
        syncParentDirectorySync(filePath);
    }
    regularJournalFile(filePath);
    const journal = readJsonSync(filePath);
    if (journalObjectExists(backup)) {
        fs.rmSync(backup, { force: true });
        try { syncParentDirectorySync(filePath); } catch {}
    }
    return journal;
}

function writeJournal(gamePath, journal) {
    writeJournalSync(journalPrimaryPath(gamePath), journal);
}

function lstatOrNull(filePath) {
    try {
        return fs.lstatSync(filePath);
    } catch (error) {
        if (error.code === 'ENOENT') return null;
        throw error;
    }
}

function assertTransactionRegularFile(filePath) {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile() || stat.isSymbolicLink()) throw invalidRecoveryJournal();
    if (process.platform !== 'win32' && stat.nlink !== 1) throw invalidRecoveryJournal();
}

function backupTargetFallback(target, journal, gamePath) {
    const gameRoot = path.resolve(gamePath);
    validateRecoveryJournal(journal, gameRoot);
    const targetRelative = path.relative(gameRoot, target);
    const backupRoot = resolveWithin(gameRoot, path.join(BACKUP_DIRECTORY_NAME, journal.transactionId));
    createDirectoriesWithin(gameRoot, path.dirname(targetRelative), 'Patch target path');
    if (lstatOrNull(target)) {
        assertTransactionRegularFile(target);
        const backup = resolveWithin(backupRoot, targetRelative);
        createDirectoriesWithin(
            gameRoot,
            path.join(BACKUP_DIRECTORY_NAME, journal.transactionId, path.dirname(targetRelative)),
            'Transaction backup path'
        );
        if (lstatOrNull(backup)) throw new Error(`A transaction backup already exists for ${targetRelative}.`);
        const operation = { type: 'restore', target: targetRelative, backup: targetRelative, state: 'pending' };
        journal.operations.push(operation);
        validateRecoveryJournal(journal, gameRoot);
        writeJournal(gamePath, journal);
        fs.renameSync(target, backup);
        operation.state = 'applied';
    } else {
        journal.operations.push({ type: 'remove', target: targetRelative, state: 'applied' });
        validateRecoveryJournal(journal, gameRoot);
    }
    writeJournal(gamePath, journal);
}

function copyPatchFileExclusive(source, target, description, expectedHash = null) {
    assertPatchFile(source, description);
    const before = fs.lstatSync(source, { bigint: true });
    if (before.size > MAX_STAGED_ARTIFACT_BYTES) {
        throw new Error(`${description} exceeds the supported artifact size limit.`);
    }

    let input = null;
    let output = null;
    let created = false;
    try {
        input = fs.openSync(source, 'r');
        const openedBefore = fs.fstatSync(input, { bigint: true });
        if (!openedBefore.isFile() || openedBefore.nlink !== 1n
            || openedBefore.dev !== before.dev || openedBefore.ino !== before.ino
            || openedBefore.size !== before.size || openedBefore.mtimeNs !== before.mtimeNs) {
            throw new Error(`${description} changed before it could be copied.`);
        }
        output = fs.openSync(target, 'wx', Number(before.mode & 0o777n));
        created = true;

        const hasher = crypto.createHash('sha256');
        const buffer = Buffer.allocUnsafe(1024 * 1024);
        let copied = 0n;
        for (;;) {
            const bytesRead = fs.readSync(input, buffer, 0, buffer.length, null);
            if (bytesRead === 0) break;
            copied += BigInt(bytesRead);
            if (copied > MAX_STAGED_ARTIFACT_BYTES) {
                throw new Error(`${description} exceeds the supported artifact size limit.`);
            }
            let written = 0;
            while (written < bytesRead) {
                written += fs.writeSync(output, buffer, written, bytesRead - written, null);
            }
            hasher.update(buffer.subarray(0, bytesRead));
        }
        fs.fsyncSync(output);

        const openedAfter = fs.fstatSync(input, { bigint: true });
        const pathAfter = fs.lstatSync(source, { bigint: true });
        if (openedAfter.dev !== openedBefore.dev || openedAfter.ino !== openedBefore.ino
            || openedAfter.size !== openedBefore.size || openedAfter.mtimeNs !== openedBefore.mtimeNs
            || pathAfter.dev !== openedBefore.dev || pathAfter.ino !== openedBefore.ino
            || pathAfter.size !== openedBefore.size || pathAfter.mtimeNs !== openedBefore.mtimeNs
            || pathAfter.nlink !== 1n) {
            throw new Error(`${description} changed while it was being copied.`);
        }
        if (copied !== openedBefore.size) {
            throw new Error(`${description} changed while it was being copied.`);
        }
        const digest = hasher.digest('hex');
        if (expectedHash && digest !== expectedHash) {
            throw new Error(`${description} changed after it was approved.`);
        }
        fs.closeSync(output);
        output = null;
        fs.closeSync(input);
        input = null;

        const published = fs.lstatSync(target, { bigint: true });
        if (!published.isFile() || published.isSymbolicLink() || published.nlink !== 1n || published.size !== copied) {
            throw new Error(`${description} could not be published safely.`);
        }
        return { size: copied, sha256: digest };
    } catch (error) {
        if (output !== null) {
            try { fs.closeSync(output); } catch {}
        }
        if (input !== null) {
            try { fs.closeSync(input); } catch {}
        }
        if (created || error?.code === 'EEXIST') {
            try { fs.rmSync(target, { force: true }); } catch {}
        }
        throw error;
    }
}

function patchCancelledError(tool = 'Patching') {
    const error = new Error(`${tool} was cancelled.`);
    error.code = 'PATCH_CANCELLED';
    return error;
}

function validatePatchSignal(signal) {
    if (signal && (typeof signal.addEventListener !== 'function'
        || typeof signal.removeEventListener !== 'function')) {
        throw new Error('Patch cancellation signal is invalid.');
    }
}

function checkPatchCancelled(signal, tool) {
    if (signal?.aborted) throw patchCancelledError(tool);
}

function toolOutputLimit(options) {
    const limit = options.maxOutputBytes ?? MAX_TOOL_OUTPUT_BYTES;
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > MAX_TOOL_OUTPUT_BYTES) {
        throw new Error('Tool output limit is invalid.');
    }
    return limit;
}

function createBoundedPatchLog() {
    const contentLimit = MAX_FULL_LOG_BYTES - Buffer.byteLength(FULL_LOG_TRUNCATED_NOTICE);
    let text = '';
    let bytes = 0;
    let truncated = false;
    return {
        append(message) {
            if (truncated) return;
            const chunk = `${message}\n`;
            const chunkBytes = Buffer.byteLength(chunk);
            if (bytes + chunkBytes <= contentLimit) {
                text += chunk;
                bytes += chunkBytes;
                return;
            }
            const remaining = Math.max(0, contentLimit - bytes);
            if (remaining > 0) {
                text += Buffer.from(chunk, 'utf8').subarray(0, remaining).toString('utf8');
            }
            bytes = contentLimit;
            truncated = true;
        },
        text() {
            return truncated ? `${text}${FULL_LOG_TRUNCATED_NOTICE}` : text;
        }
    };
}

function createToolOutputCapture(limit) {
    return {
        bytes: 0,
        text: '',
        append(data) {
            const buffer = Buffer.isBuffer(data) ? data : Buffer.from(data.toString());
            const before = this.bytes;
            this.bytes += buffer.length;
            const visible = buffer.subarray(0, Math.max(0, limit - before)).toString();
            this.text = `${this.text}${visible}`.slice(-limit);
            return visible;
        },
        overflowed() {
            return this.bytes > limit;
        }
    };
}

async function g3mtool(callback, args, gamePath, options = {}) {
    validatePatchSignal(options.signal);
    checkPatchCancelled(options.signal, 'G3MTool');
    const patcherPath = options.patcherPath || patcherPathFor();
    console.log('Running G3MTool with args:', args.join(' '));
    return new Promise((resolve, reject) => {
        const child = (options.spawnImpl || spawn)(patcherPath, args, {
            stdio: ['ignore', 'pipe', 'pipe'],
            cwd: gamePath,
            windowsHide: true,
            shell: false,
            detached: process.platform !== 'win32',
            env: childEnvironment()
        });
        activePatchers.add(child);
        let settled = false;
        const timeout = setTimeout(() => {
            if (!settled) {
                (options.terminateProcessTree || terminateProcessTree)(child);
                const error = new Error('G3MTool timed out.');
                error.code = 'PATCHER_TIMEOUT';
                finish(() => reject(error));
            }
        }, options.timeoutMs || 10 * 60 * 1000);

        const finish = action => {
            if (settled) return;
            settled = true;
            clearTimeout(timeout);
            options.signal?.removeEventListener('abort', abort);
            activePatchers.delete(child);
            action();
        };
        const abort = () => {
            if (settled) return;
            (options.terminateProcessTree || terminateProcessTree)(child);
            finish(() => reject(patchCancelledError('G3MTool')));
        };
        options.signal?.addEventListener('abort', abort, { once: true });
        if (options.signal?.aborted) abort();

        const outputLimit = toolOutputLimit(options);
        const capture = createToolOutputCapture(outputLimit);
        const appendOutput = (data, prefix) => {
            if (settled) return;
            const visible = capture.append(data);
            if (visible) callback(`${prefix}${visible}`);
            if (capture.overflowed()) {
                (options.terminateProcessTree || terminateProcessTree)(child);
                finish(() => reject(new Error(`G3MTool exceeded the aggregate stdout/stderr limit of ${outputLimit} bytes.`)));
            }
        };
        child.stdout.on('data', data => appendOutput(data, '[G3MTOOL] '));
        child.stderr.on('data', data => appendOutput(data, '[G3MTOOL/STDERR] '));
        child.on('error', error => finish(() => reject(new Error(`Could not start G3MTool: ${error.message}`))));
        child.on('close', code => finish(() => {
            if (code === 0) {
                resolve();
            } else if (capture.text.includes('normally this indicates that the source file is incorrect')) {
                reject(new Error('An xdelta patch was applied to an incompatible source file.'));
            } else {
                reject(new Error(`G3MTool exited with code ${code}.\n${capture.text}`));
            }
        }));
    });
}

async function backupTarget(target, journal, gamePath, options = {}) {
    const relativeTarget = path.relative(path.resolve(gamePath), target).split(path.sep).join('/');
    const native = await invokePatchTransaction('backup', gamePath, journal, { sidecarPath: options.patchTransactionWorkerPath }, relativeTarget);
    if (native) {
        const updated = readJsonSync(path.join(gamePath, JOURNAL_NAME), null);
        if (!updated) throw new Error('Native patch transaction did not produce a journal.');
        Object.assign(journal, updated);
        return;
    }
    backupTargetFallback(target, journal, gamePath);
}

const CHILD_ENVIRONMENT_KEYS = [
    'PATH',
    'HOME',
    'USERPROFILE',
    'TEMP',
    'TMP',
    'SystemRoot',
    'WINDIR',
    'LD_LIBRARY_PATH',
    'DYLD_LIBRARY_PATH'
];

function childEnvironment() {
    return Object.fromEntries(CHILD_ENVIRONMENT_KEYS
        .filter(name => process.env[name] !== undefined)
        .map(name => [name, process.env[name]]));
}

function terminateProcessTree(child, platform = process.platform) {
    if (!child || child.exitCode !== null) return;
    try {
        if (platform === 'win32' && Number.isSafeInteger(child.pid)) {
            const result = spawnSync('taskkill', ['/pid', String(child.pid), '/t', '/f'], {
                stdio: 'ignore',
                windowsHide: true,
                timeout: 15_000
            });
            if (!result.error && result.status === 0) return;
        } else if (Number.isSafeInteger(child.pid)) {
            process.kill(-child.pid, 'SIGKILL');
            return;
        }
    } catch {}
    try { child.kill('SIGKILL'); } catch {}
}

async function runUndertaleModScripts(group, stagingRoot, log, options = {}) {
    const executable = options.undertaleModCliPath || undertaleModCliPathFor();
    if (!fs.existsSync(executable)) {
        throw new Error('UndertaleModCli is missing from the tools directory.');
    }
    assertPatchFile(executable, 'UndertaleModCli executable');
    if (process.platform !== 'win32') fs.chmodSync(executable, 0o755);

    const targetName = path.basename(group.target);
    const input = path.join(stagingRoot, `input-${crypto.randomUUID()}-${targetName}`);
    const output = path.join(stagingRoot, `output-${crypto.randomUUID()}-${targetName}`);
    copyPatchFileExclusive(group.target, input, `Patch target "${group.relativeTarget}"`);
    const modSnapshots = new Map();
    const stagedScripts = group.patches.map(patch => {
        let modSnapshot = modSnapshots.get(patch.modRoot);
        if (!modSnapshot) {
            modSnapshot = path.join(stagingRoot, `mod-${modSnapshots.size}-${crypto.randomUUID()}`);
            copyTreeSnapshot(patch.modRoot, modSnapshot);
            if (treeSha256(modSnapshot) !== patch.modTreeHash) {
                throw new Error(`Mod resources for CSX patch "${patch.patch}" changed after they were approved.`);
            }
            modSnapshots.set(patch.modRoot, modSnapshot);
        }
        const staged = resolveWithin(modSnapshot, patch.relativeSource, { mustExist: true });
        if (sha256File(staged) !== patch.sourceHash) {
            throw new Error(`CSX patch "${patch.patch}" changed after it was approved.`);
        }
        return staged;
    });
    const args = [
        'load', input,
        '--verbose',
        '--output', output,
        '--scripts', ...stagedScripts
    ];

    validatePatchSignal(options.signal);
    checkPatchCancelled(options.signal, 'UndertaleModCli');
    log(`Running ${group.patches.length} UndertaleModTool script(s) for ${group.relativeTarget}.`);
    await new Promise((resolve, reject) => {
        const child = (options.spawnImpl || spawn)(executable, args, {
            stdio: ['ignore', 'pipe', 'pipe'],
            cwd: path.dirname(executable),
            windowsHide: true,
            shell: false,
            detached: process.platform !== 'win32',
            env: childEnvironment()
        });
        activePatchers.add(child);
        let settled = false;
        const outputLimit = toolOutputLimit(options);
        const capture = createToolOutputCapture(outputLimit);
        const append = (prefix, data) => {
            if (settled) return;
            const visible = capture.append(data);
            if (visible) log(`${prefix}${visible}`);
            if (capture.overflowed()) {
                (options.terminateProcessTree || terminateProcessTree)(child);
                finish(() => reject(new Error(`UndertaleModCli exceeded the aggregate stdout/stderr limit of ${outputLimit} bytes.`)));
            }
        };
        const finish = action => {
            if (settled) return;
            settled = true;
            clearTimeout(timeout);
            options.signal?.removeEventListener('abort', abort);
            activePatchers.delete(child);
            action();
        };
        const abort = () => {
            if (settled) return;
            (options.terminateProcessTree || terminateProcessTree)(child);
            finish(() => reject(patchCancelledError('UndertaleModCli')));
        };
        options.signal?.addEventListener('abort', abort, { once: true });
        if (options.signal?.aborted) abort();
        const timeout = setTimeout(() => {
            if (settled) return;
            (options.terminateProcessTree || terminateProcessTree)(child);
            finish(() => reject(new Error('UndertaleModCli script execution timed out.')));
        }, options.timeoutMs || 10 * 60 * 1000);
        child.stdout.on('data', data => append('[UTMT] ', data));
        child.stderr.on('data', data => append('[UTMT/STDERR] ', data));
        child.on('error', error => finish(() => reject(new Error(`Could not start UndertaleModCli: ${error.message}`))));
        child.on('close', code => finish(() => {
            if (code === 0) resolve();
            else reject(new Error(`UndertaleModCli exited with code ${code}.\n${capture.text}`));
        }));
    });

    if (!fs.existsSync(output)) throw new Error('UndertaleModCli did not produce a patched data file.');
    patchOutputSize(output, 'UndertaleModCli output');
    return output;
}

async function startGamePatch(gamePath, modFolder, mods, logCallback, progressCallback, options = {}) {
    validatePatchSignal(options.signal);
    const fullLog = createBoundedPatchLog();
    const log = (...args) => {
        const message = args.join(' ');
        console.log(message);
        fullLog.append(message);
        logCallback?.(message);
    };

    restore(gamePath);
    let plan;
    try {
        plan = options.approvedPlan || buildPatchPlan(gamePath, modFolder, mods, options);
        await approvePatchPlan(plan, options);
        recheckPlanFiles(plan);
        assertCsxRuntimeAvailable(plan, options);
    } catch (error) {
        return { patched: false, log: error.message, fullLog: fullLog.text() };
    }

    let patcherPath = null;
    if (plan.merged.length > 0) {
        try {
            patcherPath = options.patcherPath || patcherPathFor();
            if (!fs.existsSync(patcherPath)) throw new Error('G3MTool is missing from the tools directory.');
            assertPatchFile(patcherPath, 'G3MTool executable');
            if (shouldVerifyToolIntegrity(options)) verifyG3MToolExecutable(patcherPath);
        } catch (error) {
            return { patched: false, log: error.message, fullLog: fullLog.text() };
        }
    }
    let toolOptions = patcherPath ? { ...options, patcherPath } : options;

    if (plan.operationCount === 0) {
        progressCallback?.(100);
        return { patched: true, log: '', fullLog: fullLog.text() };
    }

    const scriptStagingRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'deltamod-csx-'));
    const stagedScripts = [];
    try {
        if (patcherPath && (!options.spawnImpl || options.stageToolExecutable === true)) {
            const extension = path.extname(patcherPath);
            const stagedPatcher = path.join(scriptStagingRoot, `g3mtool-${crypto.randomUUID()}${extension}`);
            copyPatchFileExclusive(
                patcherPath,
                stagedPatcher,
                'G3MTool executable',
                shouldVerifyToolIntegrity(options) ? pinnedTarget(G3MTOOL_EXECUTABLE_SHA256, 'G3MTool', process.platform, process.arch) : null
            );
            if (process.platform !== 'win32') fs.chmodSync(stagedPatcher, 0o755);
            toolOptions = { ...options, patcherPath: stagedPatcher };
        }
        for (const group of plan.scripts) {
            checkPatchCancelled(options.signal);
            stagedScripts.push({
                group,
                output: await runUndertaleModScripts(group, scriptStagingRoot, log, options)
            });
        }
    } catch (error) {
        fs.rmSync(scriptStagingRoot, { recursive: true, force: true });
        return { patched: false, log: error.message, fullLog: fullLog.text() };
    }

    const journal = {
        schemaVersion: 1,
        transactionId: `${Date.now()}-${process.pid}`,
        state: 'patching',
        startedAt: new Date().toISOString(),
        operations: []
    };
    writeJournal(gamePath, journal);
    let completed = 0;
    let remainingOutputBytes = MAX_STAGED_TOTAL_BYTES;
    const progress = () => progressCallback?.((completed / plan.operationCount) * 100);
    const verifyProducedOutput = (filePath, description) => {
        const size = patchOutputSize(filePath, description);
        if (size > remainingOutputBytes) {
            throw new Error('Patch outputs exceed the supported total size limit.');
        }
        remainingOutputBytes -= size;
    };

    try {
        for (const patch of plan.direct) {
            checkPatchCancelled(options.signal);
            assertPatchFile(patch.source, `Patch source "${patch.patch}"`);
            verifyPatchSourceHash(patch);
            if (fs.existsSync(patch.target)) assertPatchFile(patch.target, `Patch target "${patch.to}"`);
            log(`Applying ${patch.type} patch from "${patch.modName}" to ${patch.to}.`);
            await backupTarget(patch.target, journal, gamePath, options);
            checkPatchCancelled(options.signal);
            copyPatchFileExclusive(patch.source, patch.target, `Patch source "${patch.patch}"`, patch.sourceHash);
            verifyProducedOutput(patch.target, `Patch output "${patch.to}"`);
            completed += 1;
            progress();
        }

        for (const group of plan.merged) {
            checkPatchCancelled(options.signal);
            assertPatchFile(group.target, `Patch target "${group.relativeTarget}"`);
            for (const patch of group.patches) {
                assertPatchFile(patch.source, `Patch source "${patch.patch}"`);
                verifyPatchSourceHash(patch);
            }
            log(`Applying ${group.patches.length} merge patch(es) to ${group.relativeTarget}.`);
            await backupTarget(group.target, journal, gamePath, options);
            checkPatchCancelled(options.signal);
            const backup = resolveWithin(
                gamePath,
                path.join(BACKUP_DIRECTORY_NAME, journal.transactionId, group.relativeTarget),
                { mustExist: true }
            );
            const useReference = group.base?.kind === 'reference';
            if (useReference) verifyReferenceBase(group.base);
            const baseRelative = useReference ? group.base.relative : group.relativeTarget;
            const extension = path.extname(baseRelative) || '.win';
            const baseCopy = path.join(scriptStagingRoot, `base-${crypto.randomUUID()}${extension}`);
            copyPatchFileExclusive(
                useReference ? group.base.path : backup,
                baseCopy,
                useReference ? 'Windows reference data file' : `Patch target "${group.relativeTarget}"`,
                useReference ? group.base.hash : null
            );
            const patchCopies = group.patches.map((patch, index) => {
                const patchExtension = patch.type === 'g3mpatch' ? '.g3mpatch' : '.xdelta';
                const copy = path.join(scriptStagingRoot, `patch-${index}-${crypto.randomUUID()}${patchExtension}`);
                copyPatchFileExclusive(patch.source, copy, `Patch source "${patch.patch}"`, patch.sourceHash);
                return copy;
            });
            const output = path.join(scriptStagingRoot, `merge-${crypto.randomUUID()}${extension}`);
            if (group.patches.length > 1) {
                await g3mtool(log, [
                    'patch',
                    'merge',
                    baseCopy,
                    ...patchCopies,
                    '-a',
                    output
                ], scriptStagingRoot, toolOptions);
            } else {
                await g3mtool(log, [
                    'patch',
                    'apply',
                    baseCopy,
                    patchCopies[0],
                    output
                ], scriptStagingRoot, toolOptions);
            }
            verifyProducedOutput(output, `Patch output "${group.relativeTarget}"`);
            copyPatchFileExclusive(
                output,
                group.target,
                'G3MTool output',
                sha256File(output)
            );
            completed += 1;
            progress();
        }

        for (const staged of stagedScripts) {
            checkPatchCancelled(options.signal);
            assertPatchFile(staged.group.target, `Patch target "${staged.group.relativeTarget}"`);
            assertPatchFile(staged.output, 'UndertaleModCli output');
            log(`Committing ${staged.group.patches.length} CSX script patch(es) to ${staged.group.relativeTarget}.`);
            await backupTarget(staged.group.target, journal, gamePath, options);
            checkPatchCancelled(options.signal);
            verifyProducedOutput(staged.output, `Patch output "${staged.group.relativeTarget}"`);
            copyPatchFileExclusive(
                staged.output,
                staged.group.target,
                'UndertaleModCli output',
                sha256File(staged.output)
            );
            completed += 1;
            progress();
        }

        journal.state = 'patched';
        journal.completedAt = new Date().toISOString();
        writeJournal(gamePath, journal);
        return { patched: true, log: '', fullLog: fullLog.text() };
    } catch (error) {
        log(`Patching failed: ${error.message}`);
        restore(gamePath);
        return { patched: false, log: error.message, fullLog: fullLog.text() };
    } finally {
        fs.rmSync(scriptStagingRoot, { recursive: true, force: true });
    }
}

function invalidRecoveryJournal() {
    return new Error('The patch recovery journal is invalid; no game files were changed.');
}

function transactionString(value) {
    return typeof value === 'string'
        && value.length > 0
        && Buffer.byteLength(value, 'utf8') <= MAX_TRANSACTION_STRING_BYTES
        && !value.includes('\0');
}

function safeJournalDirectory(directory, options = {}) {
    let stat;
    try {
        stat = fs.lstatSync(directory);
    } catch (error) {
        if (error.code === 'ENOENT' && options.allowMissing === true) return;
        throw invalidRecoveryJournal();
    }
    if (!stat.isDirectory() || stat.isSymbolicLink()) throw invalidRecoveryJournal();
}

function validateRecoveryJournal(journal, gameRoot) {
    if (
        !journal
        || typeof journal !== 'object'
        || Object.keys(journal).some(key => !JOURNAL_KEYS.has(key))
        || journal.schemaVersion !== 1
        || !transactionString(journal.transactionId)
        || !/^\d+-\d+$/.test(journal.transactionId)
        || !['patching', 'patched'].includes(journal.state)
        || (journal.startedAt !== undefined && journal.startedAt !== null && typeof journal.startedAt !== 'string')
        || (journal.completedAt !== undefined && journal.completedAt !== null && typeof journal.completedAt !== 'string')
        || !Array.isArray(journal.operations)
        || journal.operations.length > MAX_TRANSACTION_OPERATIONS
    ) {
        throw invalidRecoveryJournal();
    }

    const backupRoot = resolveWithin(gameRoot, path.join(BACKUP_DIRECTORY_NAME, journal.transactionId));
    const targets = new Set();
    const backups = new Set();
    for (const operation of journal.operations) {
        if (
            !operation
            || typeof operation !== 'object'
            || Object.keys(operation).some(key => !JOURNAL_OPERATION_KEYS.has(key))
            || !['restore', 'remove'].includes(operation.type)
            || !['pending', 'applied'].includes(operation.state)
            || !transactionString(operation.target)
            || (operation.type === 'restore' && !transactionString(operation.backup))
            || (operation.type === 'remove' && operation.backup !== undefined && operation.backup !== null)
        ) {
            throw invalidRecoveryJournal();
        }

        const target = resolveWithin(gameRoot, operation.target);
        const targetKey = process.platform === 'win32' ? target.toLowerCase() : target;
        if (targets.has(targetKey)) throw invalidRecoveryJournal();
        targets.add(targetKey);
        safeJournalDirectory(path.dirname(target));

        if (operation.type === 'restore') {
            const backup = resolveWithin(backupRoot, operation.backup);
            const backupKey = process.platform === 'win32' ? backup.toLowerCase() : backup;
            if (backups.has(backupKey)) throw invalidRecoveryJournal();
            backups.add(backupKey);
            safeJournalDirectory(path.dirname(backup), { allowMissing: operation.state === 'pending' });
        }
    }
}

function restoreFallback(gamePath) {
    if (!gamePath || !fs.existsSync(gamePath)) return;
    const gameRoot = path.resolve(gamePath);
    const journalPath = path.join(gameRoot, JOURNAL_NAME);
    const journal = loadJournal(gameRoot);
    if (journal === undefined) return;

    validateRecoveryJournal(journal, gameRoot);

    const backupRoot = resolveWithin(gameRoot, path.join(BACKUP_DIRECTORY_NAME, journal.transactionId));
    for (const operation of [...journal.operations].reverse()) {
        const target = resolveWithin(gameRoot, operation.target);
        if (operation.type === 'restore') {
            const backup = resolveWithin(backupRoot, operation.backup);
            if (lstatOrNull(backup)) {
                assertTransactionRegularFile(backup);
                if (lstatOrNull(target)) {
                    assertTransactionRegularFile(target);
                    fs.unlinkSync(target);
                }
                safeJournalDirectory(path.dirname(target));
                fs.renameSync(backup, target);
            } else if (operation.state !== 'pending') {
                throw new Error(`Transaction backup is missing: ${operation.backup}`);
            }
        } else if (lstatOrNull(target)) {
            assertTransactionRegularFile(target);
            safeJournalDirectory(path.dirname(target));
            fs.unlinkSync(target);
        }
        journal.operations.pop();
        writeJournal(gameRoot, journal);
    }

    fs.rmSync(backupRoot, { recursive: true, force: true });
    const backupsParent = path.join(gameRoot, BACKUP_DIRECTORY_NAME);
    try {
        if (fs.readdirSync(backupsParent).length === 0) fs.rmdirSync(backupsParent);
    } catch {}
    fs.rmSync(`${journalPath}.bak`, { force: true });
    fs.rmSync(journalPath, { force: true });
    fs.rmSync(`${journalPath}.tmp`, { force: true });
    try { syncParentDirectorySync(journalPath); } catch {}
}

function restore(gamePath) {
    if (!gamePath || !fs.existsSync(gamePath)) return;
    const journalPath = path.join(path.resolve(gamePath), JOURNAL_NAME);
    const journal = loadJournal(path.resolve(gamePath));
    if (journal === undefined || !fs.existsSync(journalPath)) return;
    const native = invokePatchTransactionSync('restore', gamePath, journal || {}, {});
    if (native) return;
    restoreFallback(gamePath);
}

function stopOwnedPatchers() {
    for (const child of activePatchers) {
        terminateProcessTree(child);
    }
    activePatchers.clear();
}

module.exports = {
    buildPatchPlan,
    approvePatchPlan,
    validatePatchPlanFallback,
    patcherPathFor,
    undertaleModCliPathFor,
    verifyG3MToolExecutable,
    verifyUndertaleModCliInstallation,
    G3MTOOL_EXECUTABLE_SHA256,
    UNDERTALE_MOD_CLI_PINNED_ARTIFACTS,
    assertCsxPlatformSupported,
    assertCsxRuntimeAvailable,
    terminateProcessTree,
    startGamePatch,
    restore,
    restoreFallback,
    restoreOriginalsIfAny: restore,
    stopOwnedPatchers
};
