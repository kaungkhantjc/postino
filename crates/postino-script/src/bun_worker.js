"use strict";

// Embedded persistent Bun worker for Postino's `BunScriptEngine`.
//
// Invoked by the tiny bootstrap snippet with `(socket, preludeSource, nodeRequire)`.
// Exchanges length-prefixed binary frames over the loopback TCP socket:
//   Init:    worker sends a 0-byte ready frame once initialized.
//   Request: [u32 BE meta_json_len][meta_json] + [u32 BE body_len][raw_body_bytes]
//   Reply:   [u32 BE meta_json_len][meta_json] + [u32 BE body_len][raw_body_bytes]
//
// `process.stdin` is monitored for EOF by the bootstrap so an abrupt parent crash
// terminates the worker cleanly without leaving orphaned processes.

const { createRequire } = nodeRequire("node:module");
const path = nodeRequire("node:path");
const nodeUtil = nodeRequire("node:util");

const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const textEncoder = new TextEncoder();
const lossyDecoder = new TextDecoder("utf-8", { fatal: false });
const strictDecoder = new TextDecoder("utf-8", { fatal: true });
const EMPTY_BYTES = new Uint8Array(0);
const MAX_RANDOM_STRING_LEN = 1048576;
const ALPHANUMERIC = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

const preludeFn = new Function(preludeSource);
const workspaceRequire = createRequire(path.join(process.cwd(), "package.json"));

function makeUtil() {
    return {
        uuid() {
            return crypto.randomUUID();
        },
        now() {
            return Date.now();
        },
        isoDate() {
            return new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
        },
        randomInt(min, max) {
            let lo = Math.trunc(Number(min));
            let hi = Math.trunc(Number(max));
            if (lo > hi) {
                const tmp = lo;
                lo = hi;
                hi = tmp;
            }
            return Math.floor(Math.random() * (hi - lo + 1)) + lo;
        },
        randomString(len) {
            const n = Math.trunc(Number(len));
            if (!Number.isFinite(n) || n < 0 || n > MAX_RANDOM_STRING_LEN) {
                throw new Error(
                    "invalid argument for `randomString`: length must be between 0 and " +
                        MAX_RANDOM_STRING_LEN
                );
            }
            let out = "";
            for (let i = 0; i < n; i++) {
                out += ALPHANUMERIC[Math.floor(Math.random() * ALPHANUMERIC.length)];
            }
            return out;
        },
        base64Encode(value) {
            return Buffer.from(String(value), "utf8").toString("base64");
        },
        base64Decode(value) {
            const text = String(value);
            if (!/^[A-Za-z0-9+/]*={0,2}$/.test(text) || text.length % 4 !== 0) {
                throw new Error("invalid argument for `base64Decode`: not valid base64");
            }
            const bytes = Buffer.from(text, "base64");
            try {
                return strictDecoder.decode(bytes);
            } catch (err) {
                throw new Error(
                    "invalid argument for `base64Decode`: decoded bytes are not valid UTF-8: " +
                        String(err)
                );
            }
        },
        urlEncode(value) {
            return encodeURIComponent(String(value)).replace(/[!'()*]/g, (ch) => {
                return "%" + ch.charCodeAt(0).toString(16).toUpperCase();
            });
        },
    };
}

const utilGlobal = makeUtil();

// --- Frame I/O ------------------------------------------------------------------------------

const chunks = [];
let buffered = 0;
let closed = false;
let pendingResolve = null;
let pendingReject = null;
let pendingBytes = 0;

function tryFulfill() {
    if (pendingResolve !== null && buffered >= pendingBytes) {
        const needed = pendingBytes;
        const resolve = pendingResolve;
        pendingResolve = null;
        pendingReject = null;
        pendingBytes = 0;
        resolve(takeBytes(needed));
    }
}

function takeBytes(n) {
    if (n === 0) {
        return Buffer.alloc(0);
    }
    if (chunks.length === 1 && chunks[0].length === n) {
        buffered = 0;
        return chunks.pop();
    }
    const merged = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks, buffered);
    chunks.length = 0;
    const result = merged.subarray(0, n);
    if (merged.length > n) {
        chunks.push(merged.subarray(n));
    }
    buffered = merged.length - n;
    return result;
}

function readExact(n) {
    if (n === 0) {
        return Promise.resolve(Buffer.alloc(0));
    }
    if (buffered >= n) {
        return Promise.resolve(takeBytes(n));
    }
    if (closed) {
        return Promise.reject(new Error("IPC socket closed"));
    }
    return new Promise((resolve, reject) => {
        pendingBytes = n;
        pendingResolve = resolve;
        pendingReject = reject;
    });
}

async function readFrame() {
    const header = await readExact(4);
    const len = header.readUInt32BE(0);
    return readExact(len);
}

function writeFrame(data) {
    const payload =
        data instanceof Uint8Array
            ? Buffer.from(data.buffer, data.byteOffset, data.byteLength)
            : Buffer.from(data);
    const header = Buffer.allocUnsafe(4);
    header.writeUInt32BE(payload.length, 0);
    socket.write(header);
    if (payload.length > 0) {
        socket.write(payload);
    }
}

socket.on("data", (chunk) => {
    chunks.push(chunk);
    buffered += chunk.length;
    tryFulfill();
});

socket.on("close", () => {
    closed = true;
    if (pendingReject !== null) {
        const reject = pendingReject;
        pendingResolve = null;
        pendingReject = null;
        reject(new Error("IPC socket closed"));
    }
    process.exit(0);
});

socket.on("error", () => {
    process.exit(0);
});

// --- Script execution -----------------------------------------------------------------------

function extractLine(err, filename) {
    if (err && typeof err.line === "number" && err.line > 0) {
        return err.line;
    }
    if (!err || typeof err.stack !== "string") {
        return null;
    }
    const escaped = filename.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const match = new RegExp(escaped + ":(\\d+)").exec(err.stack);
    return match ? Number(match[1]) : null;
}

function describeForLog(value) {
    if (typeof value === "string") {
        return value;
    }
    if (value === null || value === undefined || typeof value !== "object") {
        return String(value);
    }
    if (value instanceof Error || value.name === "ResolveMessage") {
        const name = value.name || "Error";
        const msg = value.message !== undefined ? String(value.message) : "";
        return msg ? name + ": " + msg : name;
    }
    try {
        return nodeUtil.inspect(value, {
            depth: 3,
            maxArrayLength: 50,
            maxStringLength: 2048,
            breakLength: Infinity,
            compact: true,
            colors: false,
        });
    } catch (_) {
        try {
            return String(value);
        } catch (_) {
            return "[unprintable object]";
        }
    }
}

function classifyError(err, filename) {
    if (err instanceof SyntaxError || (err && err.name === "SyntaxError")) {
        return {
            kind: "syntax",
            message: err && err.message !== undefined ? String(err.message) : String(err),
            line: extractLine(err, filename),
            stack: null,
        };
    }
    if (err && typeof err === "object" && err.message !== undefined) {
        return {
            kind: "runtime",
            message: String(err.message),
            line: null,
            stack: typeof err.stack === "string" ? err.stack : null,
        };
    }
    return {
        kind: "runtime",
        message: String(err),
        line: null,
        stack: null,
    };
}

async function executeRun(meta, rawBody) {
    delete globalThis.res;
    delete globalThis.req;
    delete globalThis.vars;
    delete globalThis.env;
    delete globalThis.test;
    delete globalThis.expect;
    delete globalThis.__input;
    delete globalThis.__resBytes;
    delete globalThis.__resBodyText;
    delete globalThis.__collect;
    delete globalThis.__resOriginalText;
    delete globalThis.__resOriginalBytes;

    globalThis.__utf8Encode = (text) => textEncoder.encode(String(text));
    globalThis.__utf8Decode = (bytes) => lossyDecoder.decode(bytes);
    globalThis.__utf8ByteLen = (text) => textEncoder.encode(String(text)).byteLength;
    globalThis.util = utilGlobal;
    globalThis.__input = meta.input;

    if (meta.input.response !== null) {
        const bodyView = new Uint8Array(rawBody.buffer, rawBody.byteOffset, rawBody.byteLength);
        globalThis.__resOriginalText = () => lossyDecoder.decode(bodyView);
        globalThis.__resOriginalBytes = () => new Uint8Array(bodyView);
    }

    preludeFn();

    // Wrap prelude's console methods so circular objects, Error/ResolveMessage values, and large
    // native/WASM module exports are formatted safely without unbounded JSON.stringify allocations,
    // and intercept `console.debug` alongside `log`, `info`, `warn`, and `error`.
    const preludeConsole = globalThis.console;
    function wrapConsole(targetFn) {
        return function () {
            const parts = new Array(arguments.length);
            for (let i = 0; i < arguments.length; i++) {
                parts[i] = describeForLog(arguments[i]);
            }
            return targetFn.call(preludeConsole, parts.join(" "));
        };
    }
    globalThis.console = {
        log: wrapConsole(preludeConsole.log),
        info: wrapConsole(preludeConsole.info),
        warn: wrapConsole(preludeConsole.warn),
        error: wrapConsole(preludeConsole.error),
        debug: wrapConsole(preludeConsole.log),
    };

    let scriptError = null;
    try {
        const source = meta.script + "\n//# sourceURL=" + meta.filename;
        const fn = new AsyncFunction("require", source);
        await fn(workspaceRequire);
    } catch (err) {
        scriptError = classifyError(err, meta.filename);
    }

    const output = globalThis.__collect();
    let outBody = EMPTY_BYTES;
    if (output.response !== null) {
        if (output.response.body_kind === "text") {
            outBody = textEncoder.encode(globalThis.__resBodyText);
        } else if (output.response.body_kind === "bytes") {
            outBody = globalThis.__resBytes;
        }
    }

    return { output, scriptError, outBody };
}

async function main() {
    // Signal to Rust that the worker is initialized and ready for requests.
    writeFrame(EMPTY_BYTES);

    while (!closed) {
        const metaBuf = await readFrame();
        const bodyBuf = await readFrame();
        const meta = JSON.parse(metaBuf.toString("utf8"));
        const { output, scriptError, outBody } = await executeRun(meta, bodyBuf);
        const replyJson = JSON.stringify({
            output,
            script_error: scriptError,
        });
        writeFrame(Buffer.from(replyJson, "utf8"));
        writeFrame(outBody);
    }
}

main().catch(() => {
    process.exit(1);
});
