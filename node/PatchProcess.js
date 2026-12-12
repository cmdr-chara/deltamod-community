// Copyright © 2026 cmdr-chara
// Modified for Deltamod Community on 2026-07-29.
// Licensed under the EUPL 1.2.

const { spawnSync } = require('child_process');

const MAX_TOOL_OUTPUT_BYTES = 1024 * 1024;
const MAX_FULL_LOG_BYTES = 4 * 1024 * 1024;
const FULL_LOG_TRUNCATED_NOTICE = '\n[Patch diagnostics truncated]\n';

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


module.exports = {
    checkPatchCancelled,
    childEnvironment,
    createBoundedPatchLog,
    createToolOutputCapture,
    patchCancelledError,
    terminateProcessTree,
    toolOutputLimit,
    validatePatchSignal
};
