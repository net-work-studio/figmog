// Verification targets (NWS-2957): the screenshot runner driven by a target
// manifest, for figmog's verification loop (NWS-2951). Each target names the
// Figma node it implements, a route on the dev server and an explicit
// locator; a capture fails unless the locator matches exactly one element.
import { lstat, mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { captureToDir, type CaptureManifest, type Viewport } from "./capture.js";
import { sha256, stableJson } from "./digest.js";

/** The manifest's file name at the project root. */
export const TARGETS_FILE = "figmog.targets.json";

/** An explicit locator: a `data-testid` value, or a CSS selector. */
export type Locator = { testid: string } | { css: string };

export interface Target {
  /** Lowercase letters, digits and `-`; used in output file names. */
  name: string;
  /** The Figma node the target implements. */
  figma: { node: string };
  /** Path on the dev server, starting with `/` (query allowed). */
  route: string;
  locator: Locator;
}

/**
 * The v1 verify contract's viewports (`figmog settings`: widths 1440 and 390,
 * light, default state), with the heights the slice uses.
 */
export const CONTRACT_VIEWPORTS: readonly Viewport[] = [
  { width: 1440, height: 900 },
  { width: 390, height: 844 },
];

const NAME = /^[a-z0-9][a-z0-9-]{0,63}$/;

function fail(file: string, path: string, message: string): never {
  throw new Error(`${file}: ${path}: ${message}`);
}

function object(value: unknown, file: string, path: string, keys: readonly string[]): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) fail(file, path, "expected an object");
  const record = value as Record<string, unknown>;
  for (const key of Object.keys(record).sort()) {
    if (!keys.includes(key)) fail(file, `${path}.${key}`, "unknown key");
  }
  return record;
}

function text(value: unknown, file: string, path: string): string {
  if (typeof value !== "string" || value === "") fail(file, path, "expected a non-empty string");
  return value;
}

/**
 * Parses and validates a target manifest:
 * `{"version": 1, "targets": [{name, figma: {node}, route, locator}]}`.
 * Unknown keys, a duplicate name, a route that is not a path and a locator
 * that is not exactly one of `testid` / `css` are errors naming the JSON path.
 */
export function parseTargets(source: string, file = TARGETS_FILE): Target[] {
  let raw: unknown;
  try {
    raw = JSON.parse(source) as unknown;
  } catch (error) {
    fail(file, "$", `not JSON: ${error instanceof Error ? error.message : String(error)}`);
  }
  const top = object(raw, file, "$", ["targets", "version"]);
  if (top["version"] !== 1) fail(file, "version", "expected 1");
  if (!Array.isArray(top["targets"])) fail(file, "targets", "expected an array");
  const names = new Set<string>();
  return top["targets"].map((entry: unknown, index: number): Target => {
    const at = `targets[${index}]`;
    const target = object(entry, file, at, ["figma", "locator", "name", "route"]);
    const name = text(target["name"], file, `${at}.name`);
    if (!NAME.test(name)) fail(file, `${at}.name`, `${JSON.stringify(name)} is not lowercase letters, digits and -`);
    if (names.has(name)) fail(file, `${at}.name`, `duplicate target ${JSON.stringify(name)}`);
    names.add(name);
    const figma = object(target["figma"], file, `${at}.figma`, ["node"]);
    const route = text(target["route"], file, `${at}.route`);
    if (!route.startsWith("/") || route.startsWith("//") || /[\\\u0000-\u001f\u007f-\u009f]/u.test(route)) {
      fail(file, `${at}.route`, "expected a path on the dev server starting with /");
    }
    const locator = object(target["locator"], file, `${at}.locator`, ["css", "testid"]);
    const kinds = Object.keys(locator);
    if (kinds.length !== 1) fail(file, `${at}.locator`, 'expected exactly one of "testid" or "css"');
    const parsedLocator: Locator =
      "testid" in locator
        ? { testid: text(locator["testid"], file, `${at}.locator.testid`) }
        : { css: text(locator["css"], file, `${at}.locator.css`) };
    return { name, figma: { node: text(figma["node"], file, `${at}.figma.node`) }, route, locator: parsedLocator };
  });
}

/** A CSS string literal (double-quoted) for `value`. */
function cssString(value: string): string {
  return `"${value.replace(/[\\"]/g, (c) => `\\${c}`).replace(/[\n\r\f]/g, (c) => `\\${c.charCodeAt(0).toString(16)} `)}"`;
}

/** The CSS selector a locator stands for. */
export function locatorSelector(locator: Locator): string {
  return "testid" in locator ? `[data-testid=${cssString(locator.testid)}]` : locator.css;
}

export interface TargetCaptureOptions {
  /** Path of the target manifest. */
  manifest: string;
  /** The target's name. */
  target: string;
  /** The dev server's URL (figmog.toml `[verify] dev_server`). */
  baseUrl: string;
  outDir: string;
  /** Default: {@link CONTRACT_VIEWPORTS}. */
  viewports?: readonly Viewport[];
  executablePath?: string;
}

export interface TargetCapture {
  viewport: Viewport;
  pngPath: string;
  manifestPath: string;
  manifest: CaptureManifest;
}

export interface TargetResult {
  target: Target;
  url: string;
  selector: string;
  captures: TargetCapture[];
  /** `<outDir>/<target>.target.json`: the target and every capture. */
  summaryPath: string;
}

async function artifactMatches(path: string, digest: string): Promise<boolean> {
  try {
    return sha256(await readFile(path)) === digest;
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT") return false;
    throw error;
  }
}

async function publishGeneration(stagedDir: string, generationDir: string, captures: readonly TargetCapture[]): Promise<void> {
  try {
    await rename(stagedDir, generationDir);
    return;
  } catch (error) {
    const existing = await lstat(generationDir).catch(() => undefined);
    if (!existing?.isDirectory()) throw error;
  }
  const artifacts = captures.flatMap(({ manifest, manifestPath, pngPath }) => [
    { path: pngPath, digest: manifest.image.sha256 },
    { path: manifestPath, digest: sha256(Buffer.from(stableJson(manifest))) },
  ]);
  let repaired = false;
  for (const { path, digest } of artifacts) {
    if (!await artifactMatches(path, digest)) {
      // Staging and the generation share a filesystem, so readers see
      // the complete replacement at the same path after the rename.
      await rename(join(stagedDir, basename(path)), path);
      repaired = true;
    }
  }
  if (!repaired) return;
  for (const { path, digest } of artifacts) {
    if (!await artifactMatches(path, digest)) {
      throw new Error(`capture artifact ${JSON.stringify(path)} does not match the generation`);
    }
  }
}

/**
 * Stages one capture per viewport, then publishes or reuses a directory
 * named by the capture manifests' digest. Replaces
 * `<outDir>/<target>.target.json` with paths relative to that summary.
 * Fails (`SelectorMatchError`) when the locator matches no element or several.
 */
export async function captureTarget(options: TargetCaptureOptions): Promise<TargetResult> {
  const targets = parseTargets(await readFile(options.manifest, "utf8"), options.manifest);
  const target = targets.find((t) => t.name === options.target);
  if (target === undefined) {
    const known = targets.map((t) => t.name).sort().join(", ");
    throw new Error(`${options.manifest}: no target ${JSON.stringify(options.target)} (targets: ${known || "none"})`);
  }
  const base = new URL(options.baseUrl);
  const resolved = new URL(target.route, base);
  if (resolved.origin !== base.origin) {
    throw new Error(`${options.manifest}: target ${JSON.stringify(target.name)}: route must stay on the dev server's origin`);
  }
  const url = resolved.href;
  const selector = locatorSelector(target.locator);
  const captures: TargetCapture[] = [];
  await mkdir(options.outDir, { recursive: true });
  const summaryPath = join(options.outDir, `${target.name}.target.json`);
  const attemptDir = await mkdtemp(join(options.outDir, `.${target.name}-`));
  const stagedDir = join(attemptDir, "captures");
  const occurrences = new Map<string, number>();
  try {
    await mkdir(stagedDir);
    for (const viewport of options.viewports ?? CONTRACT_VIEWPORTS) {
      const prefix = `${target.name}-${viewport.width}x${viewport.height}`;
      const occurrence = (occurrences.get(prefix) ?? 0) + 1;
      occurrences.set(prefix, occurrence);
      const { manifest, manifestPath, pngPath } = await captureToDir({
        allowedOrigin: base.origin,
        name: occurrence === 1 ? prefix : `${prefix}-${occurrence}`,
        outDir: stagedDir,
        selector,
        url,
        viewport,
        ...(options.executablePath === undefined ? {} : { executablePath: options.executablePath }),
      });
      captures.push({ manifest, manifestPath, pngPath, viewport });
    }
    // The manifests include the filenames, viewport and capture settings,
    // and the SHA-256 of every PNG.
    const manifests = Object.fromEntries(captures.map((c) => [basename(c.manifestPath), c.manifest]));
    const digest = sha256(Buffer.from(stableJson(manifests)));
    const generationName = `${target.name}-${digest}`;
    const generationDir = join(options.outDir, generationName);
    const published = captures.map((c) => ({
      ...c,
      manifestPath: join(generationDir, basename(c.manifestPath)),
      pngPath: join(generationDir, c.manifest.image.file),
    }));
    const stagedSummary = join(attemptDir, "summary.json");
    await writeFile(stagedSummary, stableJson({
      captures: published.map((c) => ({
        image: { ...c.manifest.image, file: `${generationName}/${c.manifest.image.file}` },
        manifest: `${generationName}/${basename(c.manifestPath)}`,
        viewport: c.viewport,
      })),
      kind: "figmog-shot/target",
      selector,
      target,
      url,
      version: 1,
    }));
    // Readers see one complete generation. Keep earlier files available to
    // readers that already opened a previous summary.
    await publishGeneration(stagedDir, generationDir, published);
    await rename(stagedSummary, summaryPath);
    return { captures: published, selector, summaryPath, target, url };
  } finally {
    await rm(attemptDir, { recursive: true, force: true });
  }
}
