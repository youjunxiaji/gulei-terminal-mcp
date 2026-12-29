#!/usr/bin/env node

import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO = "youjunxiaji/gulei-terminal-mcp";
const BIN_BASE_NAME = "gulei-terminal-mcp";
const MIN_GLIBC_MAJOR = 2;
const MIN_GLIBC_MINOR = 28;

const readPackageVersion = () => {
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    const pkgPath = path.resolve(scriptDir, "..", "package.json");
    const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
    return pkg.version;
};

const hasCompatibleGlibc = () => {
    try {
        const report = process.report?.getReport?.();
        const raw = report?.header?.glibcVersionRuntime;
        if (typeof raw !== "string" || raw.trim() === "") {
            return false;
        }
        const [majorStr, minorStr = "0"] = raw.trim().split(".");
        const major = Number.parseInt(majorStr, 10);
        const minor = Number.parseInt(minorStr, 10);
        if (Number.isNaN(major) || Number.isNaN(minor)) {
            return false;
        }
        return major > MIN_GLIBC_MAJOR || (major === MIN_GLIBC_MAJOR && minor >= MIN_GLIBC_MINOR);
    } catch {
        return false;
    }
};

const resolvePlatformSpec = (platform = process.platform, arch = process.arch) => {
    if (platform === "darwin" && arch === "arm64") {
        return { target: "aarch64-apple-darwin", ext: "tar.gz", binName: BIN_BASE_NAME };
    }
    if (platform === "darwin" && arch === "x64") {
        return { target: "x86_64-apple-darwin", ext: "tar.gz", binName: BIN_BASE_NAME };
    }
    if (platform === "linux" && arch === "x64") {
        const libc = hasCompatibleGlibc() ? "gnu" : "musl";
        return { target: `x86_64-unknown-linux-${libc}`, ext: "tar.gz", binName: BIN_BASE_NAME };
    }
    if (platform === "linux" && arch === "arm64") {
        const libc = hasCompatibleGlibc() ? "gnu" : "musl";
        return { target: `aarch64-unknown-linux-${libc}`, ext: "tar.gz", binName: BIN_BASE_NAME };
    }
    if (platform === "win32" && arch === "x64") {
        return {
            target: "x86_64-pc-windows-msvc",
            ext: "zip",
            binName: `${BIN_BASE_NAME}.exe`,
        };
    }
    if (platform === "win32" && arch === "arm64") {
        return {
            target: "aarch64-pc-windows-msvc",
            ext: "zip",
            binName: `${BIN_BASE_NAME}.exe`,
        };
    }
    throw new Error(`不支持的运行平台：${platform}/${arch}`);
};

const resolveCacheRoot = () => {
    if (process.env.GULEI_TERMINAL_CACHE_DIR) {
        return path.resolve(process.env.GULEI_TERMINAL_CACHE_DIR);
    }
    if (process.platform === "win32") {
        const localAppData = process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
        return path.join(localAppData, BIN_BASE_NAME, "cache");
    }
    if (process.platform === "darwin") {
        return path.join(os.homedir(), "Library", "Caches", BIN_BASE_NAME);
    }
    const xdgCache = process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
    return path.join(xdgCache, BIN_BASE_NAME);
};

const resolveDownloadBaseUrl = (tag) => {
    const customBase = process.env.GULEI_TERMINAL_DOWNLOAD_BASE_URL;
    if (customBase && customBase.trim() !== "") {
        return customBase.trim().replace(/\/+$/, "");
    }
    return `https://github.com/${REPO}/releases/download/${tag}`;
};

const fetchBuffer = async (url) => {
    const response = await fetch(url, {
        redirect: "follow",
        headers: {
            "User-Agent": `${BIN_BASE_NAME}-npm-launcher`,
        },
    });
    if (!response.ok) {
        throw new Error(`下载失败（HTTP ${response.status}）：${url}`);
    }
    return Buffer.from(await response.arrayBuffer());
};

const parseExpectedSha256 = (checksumText, fileName) => {
    for (const rawLine of checksumText.split(/\r?\n/)) {
        const line = rawLine.trim();
        if (!line) {
            continue;
        }
        const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
        if (match && path.basename(match[2].trim()) === fileName) {
            return match[1].toLowerCase();
        }
    }
    throw new Error(`SHA256SUMS.txt 中未找到 ${fileName} 的校验和`);
};

const extractArchive = (archivePath, extractDir, ext) => {
    if (ext === "tar.gz") {
        const result = spawnSync("tar", ["-xzf", archivePath, "-C", extractDir], {
            stdio: "pipe",
            encoding: "utf8",
        });
        if (result.status !== 0) {
            throw new Error(`解压 tar.gz 失败：${result.stderr || result.error?.message || result.status}`);
        }
        return;
    }

    const tarResult = spawnSync("tar", ["-xf", archivePath, "-C", extractDir], {
        stdio: "pipe",
        encoding: "utf8",
    });
    if (tarResult.status === 0) {
        return;
    }

    const escapedSrc = archivePath.replace(/'/g, "''");
    const escapedDst = extractDir.replace(/'/g, "''");
    const psResult = spawnSync(
        "powershell.exe",
        [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            `Expand-Archive -LiteralPath '${escapedSrc}' -DestinationPath '${escapedDst}' -Force`,
        ],
        {
            stdio: "pipe",
            encoding: "utf8",
        },
    );
    if (psResult.status !== 0) {
        throw new Error(`解压 zip 失败：${psResult.stderr || psResult.error?.message || psResult.status}`);
    }
};

const ensureBinary = async (version) => {
    const tag = `v${version}`;
    const spec = resolvePlatformSpec();
    const cacheRoot = resolveCacheRoot();
    const targetDir = path.join(cacheRoot, tag, spec.target);
    const binPath = path.join(targetDir, spec.binName);

    if (fs.existsSync(binPath)) {
        return binPath;
    }

    const archiveStem = `${BIN_BASE_NAME}-${tag}-${spec.target}`;
    const archiveName = `${archiveStem}.${spec.ext}`;
    const baseUrl = resolveDownloadBaseUrl(tag);
    const archiveUrl = `${baseUrl}/${archiveName}`;
    const checksumUrl = `${baseUrl}/SHA256SUMS.txt`;

    process.stderr.write(`[${BIN_BASE_NAME}] 首次运行，正在下载 ${archiveName} ...\n`);
    const [archiveBytes, checksumBytes] = await Promise.all([
        fetchBuffer(archiveUrl),
        fetchBuffer(checksumUrl),
    ]);

    const expectedSha = parseExpectedSha256(checksumBytes.toString("utf8"), archiveName);
    const actualSha = crypto.createHash("sha256").update(archiveBytes).digest("hex");
    if (actualSha !== expectedSha) {
        throw new Error(`SHA256 校验失败：期望 ${expectedSha}，实际 ${actualSha}`);
    }

    fs.mkdirSync(targetDir, { recursive: true });
    const tempDir = fs.mkdtempSync(path.join(targetDir, ".tmp-"));
    try {
        const archivePath = path.join(tempDir, archiveName);
        const extractDir = path.join(tempDir, "extract");
        fs.writeFileSync(archivePath, archiveBytes);
        fs.mkdirSync(extractDir, { recursive: true });
        extractArchive(archivePath, extractDir, spec.ext);

        const extractedBin = path.join(extractDir, archiveStem, spec.binName);
        if (!fs.existsSync(extractedBin)) {
            throw new Error(`归档中缺少可执行文件：${extractedBin}`);
        }
        if (process.platform !== "win32") {
            fs.chmodSync(extractedBin, 0o755);
        }

        try {
            fs.renameSync(extractedBin, binPath);
        } catch (err) {
            if (!fs.existsSync(binPath)) {
                throw err;
            }
        }
    } finally {
        fs.rmSync(tempDir, { recursive: true, force: true });
    }

    return binPath;
};

const runBinary = (binPath, args) => {
    const child = spawn(binPath, args, {
        stdio: "inherit",
        windowsHide: false,
    });

    const forwardSignal = (signal) => {
        if (!child.killed) {
            child.kill(signal);
        }
    };

    process.on("SIGINT", () => forwardSignal("SIGINT"));
    process.on("SIGTERM", () => forwardSignal("SIGTERM"));

    child.on("error", (err) => {
        process.stderr.write(`[${BIN_BASE_NAME}] 启动原生二进制失败：${err.message}\n`);
        process.exit(1);
    });

    child.on("exit", (code, signal) => {
        if (signal) {
            process.kill(process.pid, signal);
            return;
        }
        process.exit(code ?? 1);
    });
};

const main = async () => {
    const version = readPackageVersion();
    const binPath = await ensureBinary(version);
    runBinary(binPath, process.argv.slice(2));
};

main().catch((err) => {
    process.stderr.write(`[${BIN_BASE_NAME}] ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
});
