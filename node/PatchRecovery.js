const fs = require('fs');
const path = require('path');
const { isWithin, resolveWithin, validateRelativePath } = require('./security/PathSecurity');
const {
    BACKUP_DIRECTORY_NAME,
    JOURNAL_NAME,
    loadJournal,
    lstatOrNull,
    syncParentDirectorySync,
    writeJournal
} = require('./storage/PatchJournalStore');

const MAX_TRANSACTION_OPERATIONS = 10_000;
const MAX_TRANSACTION_STRING_BYTES = 32_768;
const JOURNAL_KEYS = new Set(['schemaVersion', 'transactionId', 'state', 'startedAt', 'completedAt', 'operations']);
const JOURNAL_OPERATION_KEYS = new Set(['type', 'target', 'backup', 'state']);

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

module.exports = {
    backupTargetFallback,
    restoreFallback
};
