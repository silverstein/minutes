import { createHash, createPublicKey, verify as verifyEd25519 } from "crypto";
import { gunzip } from "zlib";
import { promisify } from "util";
import { basename, dirname, join } from "path";
import {
  chmod,
  copyFile,
  mkdir,
  mkdtemp,
  readFile,
  rename,
  rm,
  stat,
  writeFile,
} from "fs/promises";

type ExecFileAsync = (
  file: string,
  args: readonly string[],
  options?: { timeout?: number; env?: NodeJS.ProcessEnv }
) => Promise<unknown>;

const gunzipAsync = promisify(gunzip);

export const MACOS_SHERPA_ARCHIVE = "minutes-macos-arm64-sherpa-shared.tar.gz";
export const MACOS_LEGACY_SHERPA_ARCHIVE = "minutes-macos-arm64-sherpa.tar.gz";
/** Shared libraries the plugin loads from its own directory (@loader_path). */
const MACOS_SHERPA_LIBRARIES = ["libsherpa-onnx-c-api.dylib", "libonnxruntime.dylib"];
export const MACOS_BARE_BINARY = "minutes-macos-arm64";

export class ReleaseAssetUnavailableError extends Error {
  readonly assetName: string;

  constructor(assetName: string, message: string) {
    super(message);
    this.name = "ReleaseAssetUnavailableError";
    this.assetName = assetName;
  }
}

export type Sha256Entry = {
  filename: string;
  sha256: string;
};

// The same minisign public key as `tauri/src-tauri/tauri.conf.json`'s updater
// configuration. It is not a secret: publishing it here lets the MCP installer
// verify that SHA256SUMS.txt itself came from the release signing key before
// trusting any checksum in it.
export const UPDATER_PUBLIC_KEY_BASE64 =
  "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEUyMjA0OUE4OTg1RjhCNDYKUldSR2kxK1lxRWtnNHRKQ2ZxenRqN1V6cFhCSUFDT0tZVTBHUk1LdGJuOFJzdTVkd2xsNjZFQTUK";
const SHA256SUMS_ASSET = "SHA256SUMS.txt";
const SHA256SUMS_SIGNATURE_ASSET = `${SHA256SUMS_ASSET}.sig`;

export type MinisignPublicKey = {
  keyId: Buffer;
  publicKey: Buffer;
};

function minisignText(encodedOrText: string, kind: string): string {
  const trimmed = encodedOrText.trim();
  if (trimmed.startsWith("untrusted comment:")) return trimmed;
  const decoded = Buffer.from(trimmed, "base64").toString("utf8").trim();
  if (!decoded.startsWith("untrusted comment:")) {
    throw new Error(`invalid ${kind}: expected a minisign text or base64-encoded minisign text`);
  }
  return decoded;
}

function base64Lines(
  lines: string[],
  index: number,
  expectedLength: number,
  kind: string
): Buffer {
  const value = Buffer.from(lines[index]?.trim() ?? "", "base64");
  if (value.length !== expectedLength) {
    throw new Error(`invalid ${kind}: malformed base64 payload`);
  }
  return value;
}

export function parseMinisignPublicKey(encodedOrText: string): MinisignPublicKey {
  const lines = minisignText(encodedOrText, "public key").split(/\r?\n/);
  if (lines.length < 2) {
    throw new Error("invalid public key: missing key payload");
  }
  const key = base64Lines(lines, 1, 42, "public key");
  if (key.subarray(0, 2).toString("ascii") !== "Ed") {
    throw new Error("invalid public key: unsupported algorithm");
  }
  return {
    keyId: Buffer.from(key.subarray(2, 10)),
    publicKey: Buffer.from(key.subarray(10)),
  };
}

function ed25519Key(publicKey: Buffer) {
  return createPublicKey({
    key: {
      kty: "OKP",
      crv: "Ed25519",
      x: publicKey.toString("base64url"),
    },
    format: "jwk",
  });
}

/**
 * Verify a Tauri/minisign signature over exact bytes.
 *
 * Tauri writes `.sig` as base64-encoded minisign text. The inner signature uses
 * the modern `ED` form: Ed25519 over the BLAKE2b-512 digest of the artifact.
 * The fourth line is a second Ed25519 signature over the artifact signature
 * plus the trusted comment, which is what makes the embedded `file:` metadata
 * tamper-evident. Legacy unhashed `Ed` signatures are intentionally rejected.
 */
export function verifyMinisignSignedContent(options: {
  content: Buffer;
  signature: string;
  publicKey: MinisignPublicKey;
  expectedFileName?: string;
}): void {
  const lines = minisignText(options.signature, "signature").split(/\r?\n/);
  if (lines.length !== 4 || !lines[2].startsWith("trusted comment: ")) {
    throw new Error("invalid signature: expected a four-line minisign signature");
  }
  const signed = base64Lines(lines, 1, 74, "signature");
  if (signed.subarray(0, 2).toString("ascii") !== "ED") {
    throw new Error("invalid signature: unsupported or legacy algorithm");
  }
  const keyId = signed.subarray(2, 10);
  if (!keyId.equals(options.publicKey.keyId)) {
    throw new Error("signature verification failed: key id mismatch");
  }
  const signature = signed.subarray(10);
  const trustedComment = lines[2].slice("trusted comment: ".length);
  const globalSignature = base64Lines(lines, 3, 64, "signature");
  const key = ed25519Key(options.publicKey.publicKey);

  if (
    options.expectedFileName !== undefined &&
    !new RegExp(
      `(?:^|\\t)file:${options.expectedFileName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(?:\\t|$)`
    ).test(trustedComment)
  ) {
    throw new Error("signature verification failed: trusted file name mismatch");
  }
  if (
    !verifyEd25519(
      null,
      Buffer.concat([signature, Buffer.from(trustedComment, "utf8")]),
      key,
      globalSignature
    )
  ) {
    throw new Error("signature verification failed: trusted comment mismatch");
  }
  const digest = createHash("blake2b-512").update(options.content).digest();
  if (!verifyEd25519(null, digest, key, signature)) {
    throw new Error("signature verification failed: content mismatch");
  }
}

function updaterPublicKey(): MinisignPublicKey {
  return parseMinisignPublicKey(UPDATER_PUBLIC_KEY_BASE64);
}

export function parseSha256Sums(raw: string): Sha256Entry[] {
  const entries: Sha256Entry[] = [];

  for (const line of raw.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;

    const match = trimmed.match(/^([a-fA-F0-9]{64})[ \t]+[* ]?(.+)$/);
    if (!match) continue;

    const [, sha256, filename] = match;
    entries.push({
      filename: filename.trim(),
      sha256: sha256.toLowerCase(),
    });
  }

  return entries;
}

export function findSha256ForAsset(raw: string, assetName: string): string | null {
  for (const entry of parseSha256Sums(raw)) {
    if (entry.filename === assetName || basename(entry.filename) === assetName) {
      return entry.sha256;
    }
  }
  return null;
}

export async function computeFileSha256(path: string): Promise<string> {
  const bytes = await readFile(path);
  return createHash("sha256").update(bytes).digest("hex");
}

export async function verifyDownloadedAsset(
  path: string,
  expectedSha256: string
): Promise<void> {
  const actual = await computeFileSha256(path);
  if (actual !== expectedSha256.toLowerCase()) {
    throw new Error(
      `checksum mismatch: expected ${expectedSha256.toLowerCase()}, got ${actual}`
    );
  }
}

function tarString(header: Buffer, offset: number, length: number): string {
  const field = header.subarray(offset, offset + length);
  const nul = field.indexOf(0);
  return field.subarray(0, nul === -1 ? field.length : nul).toString("utf8").trim();
}

function tarSize(header: Buffer): number {
  const raw = tarString(header, 124, 12).replace(/\0/g, "").trim();
  if (!/^[0-7]+$/.test(raw)) {
    throw new Error(`invalid tar entry size ${JSON.stringify(raw)}`);
  }
  return Number.parseInt(raw, 8);
}

/**
 * Extract the fixed files from the macOS sherpa release archive.
 *
 * Both generations use one fixed directory: the CLI and plugin, optionally
 * accompanied by the complete pair of shared libraries. Partial pairs fail.
 * Keeping this reader deliberately narrow avoids a package dependency and,
 * more importantly, prevents path traversal, links, devices, or unexpected
 * files from ever being materialized. The archive itself is SHA-256 verified
 * before this function is called.
 */
export async function extractMacSherpaArchive(options: {
  archivePath: string;
  destDir: string;
}): Promise<{ binaryPath: string; pluginPath: string; libraryPaths: string[] }> {
  const compressed = await readFile(options.archivePath);
  const tar = await gunzipAsync(compressed);
  const expected = new Map<string, Buffer>();
  const root = "minutes-macos-arm64-sherpa";
  const requiredNames = [
    `${root}/minutes`,
    `${root}/libminutes_sherpa.dylib`,
  ];
  const expectedNames = new Set([
    ...requiredNames,
    ...MACOS_SHERPA_LIBRARIES.map((name) => `${root}/${name}`),
  ]);

  let offset = 0;
  while (offset + 512 <= tar.length) {
    const header = tar.subarray(offset, offset + 512);
    if (header.every((byte) => byte === 0)) break;

    const name = tarString(header, 0, 100);
    const prefix = tarString(header, 345, 155);
    const archivePath = `${prefix ? `${prefix}/` : ""}${name}`.replace(/^\.\//, "");
    const size = tarSize(header);
    const type = String.fromCharCode(header[156] || 0);
    const dataStart = offset + 512;
    const dataEnd = dataStart + size;
    if (dataEnd > tar.length) {
      throw new Error(`truncated tar entry ${archivePath}`);
    }

    if (type === "\0" || type === "0") {
      if (!expectedNames.has(archivePath)) {
        throw new Error(`unexpected file in macOS sherpa archive: ${archivePath}`);
      }
      if (expected.has(archivePath)) {
        throw new Error(`duplicate file in macOS sherpa archive: ${archivePath}`);
      }
      expected.set(archivePath, Buffer.from(tar.subarray(dataStart, dataEnd)));
    } else if (type !== "5" && type !== "x" && type !== "g") {
      throw new Error(`unsupported tar entry type ${JSON.stringify(type)} for ${archivePath}`);
    }

    offset = dataStart + Math.ceil(size / 512) * 512;
  }

  const sharedNames = MACOS_SHERPA_LIBRARIES.map((name) => `${root}/${name}`);
  if (sharedNames.some((name) => expected.has(name))) requiredNames.push(...sharedNames);
  for (const name of requiredNames) {
    if (!expected.has(name)) {
      throw new Error(`macOS sherpa archive is missing ${name}`);
    }
  }

  await mkdir(options.destDir, { recursive: true });
  const binaryPath = join(options.destDir, "minutes");
  const pluginPath = join(options.destDir, "libminutes_sherpa.dylib");
  await writeFile(binaryPath, expected.get(`${root}/minutes`)!, { mode: 0o755 });
  await writeFile(pluginPath, expected.get(`${root}/libminutes_sherpa.dylib`)!, {
    mode: 0o755,
  });
  const libraryPaths: string[] = [];
  for (const name of MACOS_SHERPA_LIBRARIES) {
    if (!expected.has(`${root}/${name}`)) continue;
    const libraryPath = join(options.destDir, name);
    await writeFile(libraryPath, expected.get(`${root}/${name}`)!, { mode: 0o755 });
    libraryPaths.push(libraryPath);
  }
  return { binaryPath, pluginPath, libraryPaths };
}

/**
 * Commit a verified binary/plugin pair. The binary rename is the commit point:
 * it is never touched until the staged binary passes `--version`. If that
 * final rename fails, restore the previous plugin so callers never observe a
 * completed-but-partial install.
 */
export async function atomicReplaceMacSherpaFiles(options: {
  stagedBinaryPath: string;
  stagedPluginPath: string;
  /** Shared libraries the plugin loads from its own directory. */
  stagedLibraryPaths?: string[];
  targetBinaryPath: string;
  targetPluginPath: string;
  backupDir: string;
}): Promise<void> {
  // Libraries land beside the plugin under their own names, before the plugin
  // that needs them, so a plugin is never visible without its libraries.
  const targetDir = dirname(options.targetPluginPath);
  const companions = [
    ...(options.stagedLibraryPaths ?? []).map((staged) => ({
      staged,
      target: join(targetDir, basename(staged)),
    })),
    { staged: options.stagedPluginPath, target: options.targetPluginPath },
  ];
  const replaced: { target: string; backup: string | null }[] = [];

  const restore = async () => {
    for (const { target, backup } of replaced.reverse()) {
      if (backup) {
        await rename(backup, target).catch(() => {});
      } else {
        await rm(target, { force: true }).catch(() => {});
      }
    }
  };

  try {
    for (const [index, { staged, target }] of companions.entries()) {
      const backup = join(options.backupDir, `previous-${index}-${basename(target)}`);
      let hadFile = false;
      try {
        await stat(target);
        hadFile = true;
        await copyFile(target, backup);
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
      }
      await rename(staged, target);
      replaced.push({ target, backup: hadFile ? backup : null });
    }
    await rename(options.stagedBinaryPath, options.targetBinaryPath);
  } catch (error) {
    await restore();
    throw error;
  } finally {
    for (const { backup } of replaced) {
      if (backup) await rm(backup, { force: true }).catch(() => {});
    }
  }
}

export type MacSherpaInstallResult = {
  assetName: string;
  usedFallback: boolean;
};

/** Install the signed macOS sherpa archive, falling back only when unavailable. */
export async function installMacSherpaArchiveWithFallback(options: {
  installDir: string;
  execFileAsync: ExecFileAsync;
  baseUrl?: string;
  log?: (message: string) => void;
  downloadAsset?: typeof downloadReleaseBinaryWithChecksum;
  extractArchive?: typeof extractMacSherpaArchive;
  verifyExecutable?: (binaryPath: string) => Promise<void>;
}): Promise<MacSherpaInstallResult> {
  const log = options.log ?? (() => {});
  const downloadAsset = options.downloadAsset ?? downloadReleaseBinaryWithChecksum;
  const extractArchive = options.extractArchive ?? extractMacSherpaArchive;
  await mkdir(options.installDir, { recursive: true });
  const temporaryDir = await mkdtemp(join(options.installDir, ".minutes-sherpa-install-"));

  try {
    let assetName: string | undefined;
    let archivePath = "";
    for (const candidate of [MACOS_SHERPA_ARCHIVE, MACOS_LEGACY_SHERPA_ARCHIVE]) {
      archivePath = join(temporaryDir, candidate);
      try {
        await downloadAsset({
          binaryName: candidate,
          targetPath: archivePath,
          execFileAsync: options.execFileAsync,
          baseUrl: options.baseUrl,
        });
        assetName = candidate;
        break;
      } catch (error) {
        if (!(error instanceof ReleaseAssetUnavailableError)) throw error;
        log(`[Minutes] ${candidate} is unavailable in this release; trying the compatible fallback`);
      }
    }
    if (!assetName) {
      const targetBinaryPath = join(options.installDir, "minutes");
      await downloadAsset({
        binaryName: MACOS_BARE_BINARY,
        targetPath: targetBinaryPath,
        execFileAsync: options.execFileAsync,
        baseUrl: options.baseUrl,
      });
      await chmod(targetBinaryPath, 0o755);
      return { assetName: MACOS_BARE_BINARY, usedFallback: true };
    }

    const extractedDir = join(temporaryDir, "extracted");
    await mkdir(extractedDir, { recursive: true });
    const { binaryPath, pluginPath, libraryPaths } = await extractArchive({
      archivePath,
      destDir: extractedDir,
    });
    await chmod(binaryPath, 0o755);

    const verifyExecutable = options.verifyExecutable ?? (async (path: string) => {
      await options.execFileAsync(path, ["--version"], { timeout: 5000 });
    });
    await verifyExecutable(binaryPath);

    await atomicReplaceMacSherpaFiles({
      stagedBinaryPath: binaryPath,
      stagedPluginPath: pluginPath,
      stagedLibraryPaths: libraryPaths,
      targetBinaryPath: join(options.installDir, "minutes"),
      targetPluginPath: join(options.installDir, "libminutes_sherpa.dylib"),
      backupDir: temporaryDir,
    });
    return { assetName, usedFallback: assetName !== MACOS_SHERPA_ARCHIVE };
  } finally {
    await rm(temporaryDir, { recursive: true, force: true }).catch(() => {});
  }
}

/**
 * Extract a zip on Windows via PowerShell's Expand-Archive.
 *
 * The paths travel in the environment, never in the command text. Two ways to
 * get this wrong, both of which shipped:
 *
 * - Interpolating into a single-quoted PowerShell string breaks on a home
 *   directory containing an apostrophe (`C:\Users\O'Brien`).
 * - Passing them as trailing arguments and reading `$args[0]` does not work at
 *   all: `powershell -Command` appends trailing arguments to the command text
 *   and leaves `$args` empty (only `-File` binds them), so `$args[0]` is
 *   `$null` and `Expand-Archive` rejects the parameter on every machine.
 *
 * `$env:` lookups are read at runtime and are never parsed as script, so no
 * value of either path can alter the command.
 */
export async function extractZipWithPowerShell(options: {
  archivePath: string;
  destDir: string;
  execFileAsync: ExecFileAsync;
}): Promise<void> {
  const { archivePath, destDir, execFileAsync } = options;
  await execFileAsync(
    "powershell",
    [
      "-NoProfile",
      "-NonInteractive",
      "-Command",
      "Expand-Archive -Path $env:MINUTES_ZIP_PATH -DestinationPath $env:MINUTES_ZIP_DEST -Force",
    ],
    {
      timeout: 120000,
      env: {
        ...process.env,
        MINUTES_ZIP_PATH: archivePath,
        MINUTES_ZIP_DEST: destDir,
      },
    }
  );
}

export async function downloadReleaseBinaryWithChecksum(options: {
  binaryName: string;
  targetPath: string;
  execFileAsync: ExecFileAsync;
  baseUrl?: string;
  updaterKey?: MinisignPublicKey;
}): Promise<void> {
  const { binaryName, targetPath, execFileAsync } = options;
  const baseUrl =
    options.baseUrl ?? "https://github.com/silverstein/minutes/releases/latest/download";
  const sumsUrl = `${baseUrl}/${SHA256SUMS_ASSET}`;
  const sumsSignatureUrl = `${baseUrl}/${SHA256SUMS_SIGNATURE_ASSET}`;
  const binaryUrl = `${baseUrl}/${binaryName}`;
  const tempSumsPath = `${targetPath}.SHA256SUMS.tmp`;
  const tempSumsSignaturePath = `${targetPath}.SHA256SUMS.sig.tmp`;
  const tempBinaryPath = `${targetPath}.download`;

  try {
    await execFileAsync("curl", ["-fSL", "-o", tempSumsPath, sumsUrl], {
      timeout: 30000,
    });
    await execFileAsync("curl", ["-fSL", "-o", tempSumsSignaturePath, sumsSignatureUrl], {
      timeout: 30000,
    });
    const sumsBytes = await readFile(tempSumsPath);
    const sumsSignature = await readFile(tempSumsSignaturePath, "utf8");
    verifyMinisignSignedContent({
      content: sumsBytes,
      signature: sumsSignature,
      publicKey: options.updaterKey ?? updaterPublicKey(),
      expectedFileName: SHA256SUMS_ASSET,
    });

    const sums = sumsBytes.toString("utf8");
    const expectedSha256 = findSha256ForAsset(sums, binaryName);
    if (!expectedSha256) {
      throw new ReleaseAssetUnavailableError(
        binaryName,
        `SHA256SUMS.txt has no entry for ${binaryName}`
      );
    }

    try {
      await execFileAsync("curl", ["-fSL", "-o", tempBinaryPath, binaryUrl], {
        timeout: 120000,
      });
    } catch (error) {
      const stderr = String((error as { stderr?: unknown })?.stderr ?? "");
      if (/\b404\b|not found/i.test(stderr)) {
        throw new ReleaseAssetUnavailableError(
          binaryName,
          `${binaryName} returned HTTP 404`
        );
      }
      throw error;
    }
    await verifyDownloadedAsset(tempBinaryPath, expectedSha256);
    await rename(tempBinaryPath, targetPath);
  } catch (error) {
    await rm(tempBinaryPath, { force: true }).catch(() => {});
    throw error;
  } finally {
    await rm(tempSumsPath, { force: true }).catch(() => {});
    await rm(tempSumsSignaturePath, { force: true }).catch(() => {});
  }
}
