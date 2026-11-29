// Verification targets (NWS-2957): the runner wrapped for figmog's verify
// loop, driven by a target manifest with explicit locators.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { createServer, type RequestListener } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { after, before, describe, test, type TestContext } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { captureTarget, locatorSelector, parseTargets, SelectorMatchError } from "../src/index.js";
import { sha256 } from "../src/digest.js";
import { decodePng } from "../src/png.js";
import { serveFixtures } from "./server.js";

const CLI = fileURLToPath(new URL("../src/cli.js", import.meta.url));

const MANIFEST = {
  version: 1,
  targets: [
    { name: "card", figma: { node: "1:2" }, route: "/card.html", locator: { testid: "card" } },
    { name: "missing", figma: { node: "1:3" }, route: "/card.html", locator: { testid: "nope" } },
    { name: "tags", figma: { node: "1:4" }, route: "/card.html?x=1", locator: { css: ".card__tag" } },
  ],
};

let origin = "";
let close: () => Promise<void> = async () => {};
let work = "";
let manifest = "";

before(async () => {
  ({ origin, close } = await serveFixtures());
  work = await mkdtemp(join(tmpdir(), "figmog-target-"));
  manifest = join(work, "figmog.targets.json");
  await writeFile(manifest, JSON.stringify(MANIFEST));
});

after(async () => {
  await close();
  await rm(work, { recursive: true, force: true });
});

async function serve(t: TestContext, handler: RequestListener): Promise<string> {
  const server = createServer(handler);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise<void>((resolve, reject) => server.close((error) => error ? reject(error) : resolve())));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}

describe("target manifest", () => {
  test("parses and turns locators into selectors", () => {
    const targets = parseTargets(JSON.stringify(MANIFEST));
    assert.deepEqual(
      targets.map((t) => [t.name, locatorSelector(t.locator)]),
      [
        ["card", '[data-testid="card"]'],
        ["missing", '[data-testid="nope"]'],
        ["tags", ".card__tag"],
      ],
    );
    assert.equal(locatorSelector({ testid: 'a"b\\c\nd' }), '[data-testid="a\\"b\\\\c\\a d"]');
  });

  test("rejects invalid manifests, naming the JSON path", () => {
    const target = MANIFEST.targets[0];
    const cases: [unknown, RegExp][] = [
      [{ version: 2, targets: [] }, /version: expected 1/],
      [{ version: 1 }, /targets: expected an array/],
      [{ version: 1, targets: [], extra: 1 }, /\$\.extra: unknown key/],
      [{ version: 1, targets: [{ ...target, viewport: 1 }] }, /targets\[0\]\.viewport: unknown key/],
      [{ version: 1, targets: [{ ...target, name: "Card" }] }, /targets\[0\]\.name: "Card" is not lowercase/],
      [{ version: 1, targets: [target, target] }, /targets\[1\]\.name: duplicate target "card"/],
      [{ version: 1, targets: [{ ...target, route: "https://evil.example/" }] }, /targets\[0\]\.route: expected a path/],
      [{ version: 1, targets: [{ ...target, route: "//evil.example/" }] }, /targets\[0\]\.route/],
      [{ version: 1, targets: [{ ...target, locator: {} }] }, /locator: expected exactly one/],
      [{ version: 1, targets: [{ ...target, locator: { testid: "a", css: "b" } }] }, /locator: expected exactly one/],
      [{ version: 1, targets: [{ ...target, locator: { xpath: "//a" } }] }, /locator\.xpath: unknown key/],
      [{ version: 1, targets: [{ ...target, figma: {} }] }, /figma\.node: expected a non-empty string/],
    ];
    for (const [value, message] of cases) {
      assert.throws(() => parseTargets(JSON.stringify(value), "t.json"), message, JSON.stringify(value));
    }
    assert.throws(() => parseTargets("{", "t.json"), /t\.json: \$: not JSON/);
  });

  test("rejects URL separator escapes and control characters in routes", () => {
    const target = MANIFEST.targets[0];
    const routes = ["/\\evil.example/x", "/\t/evil.example/x", "/\n/evil.example/x", "/\r/evil.example/x"];
    for (let code = 0; code <= 0x9f; code++) {
      if (code < 0x20 || code >= 0x7f) routes.push(`/card${String.fromCharCode(code)}.html`);
    }
    for (const route of routes) {
      assert.throws(
        () => parseTargets(JSON.stringify({ version: 1, targets: [{ ...target, route }] }), "t.json"),
        /t\.json: targets\[0\]\.route: expected a path on the dev server/,
        JSON.stringify(route),
      );
    }
    assert.equal(
      parseTargets(JSON.stringify({ version: 1, targets: [{ ...target, route: "/card.html?next=%2F%2Fevil.example" }] }))[0]?.route,
      "/card.html?next=%2F%2Fevil.example",
    );
  });
});

describe("captureTarget", () => {
  test("repairs missing and damaged artifacts when recapturing the same generation", async () => {
    const outDir = join(work, "repair");
    const options = { baseUrl: origin, manifest, outDir, target: "card", viewports: [{ width: 390, height: 844 }] };
    const first = await captureTarget(options);
    const original = first.captures[0];
    assert.ok(original);
    const summary = await readFile(first.summaryPath, "utf8");
    const png = await readFile(original.pngPath);
    const captureManifest = await readFile(original.manifestPath);
    const manifestInode = (await stat(original.manifestPath)).ino;
    const files = (await readdir(outDir, { recursive: true })).sort();

    await rm(original.pngPath);
    assert.deepEqual(await captureTarget(options), first);
    assert.deepEqual(await readFile(original.pngPath), png);
    assert.equal((await stat(original.manifestPath)).ino, manifestInode);

    await writeFile(original.pngPath, png.subarray(0, 8));
    await writeFile(original.manifestPath, "{}");
    assert.deepEqual(await captureTarget(options), first);
    assert.deepEqual(await readFile(original.pngPath), png);
    assert.deepEqual(await readFile(original.manifestPath), captureManifest);
    assert.equal(await readFile(first.summaryPath, "utf8"), summary);
    assert.deepEqual((await readdir(outDir, { recursive: true })).sort(), files);
  });

  test("reuses identical evidence and publishes a new generation only when captures change", async (t) => {
    let label = "Original card";
    const dev = await serve(t, (_request, response) => {
      response.writeHead(200, { "content-type": "text/html" }).end(`<article data-testid="card">${label}</article>`);
    });
    const outDir = join(work, "stable-rerun");
    const options = { baseUrl: dev, manifest, outDir, target: "card", viewports: [{ width: 390, height: 844 }] };
    const first = await captureTarget(options);
    const original = first.captures[0];
    assert.ok(original);
    const originalPng = await readFile(original.pngPath);
    const originalManifest = await readFile(original.manifestPath);
    const summary = await readFile(first.summaryPath, "utf8");
    const files = (await readdir(outDir, { recursive: true })).sort();

    const second = await captureTarget(options);
    const repeated = second.captures[0];
    assert.ok(repeated);
    assert.deepEqual(await readFile(repeated.pngPath), originalPng);
    assert.deepEqual(await readFile(repeated.manifestPath), originalManifest);
    assert.equal(await readFile(second.summaryPath, "utf8"), summary);
    assert.deepEqual(second.captures, first.captures);
    assert.deepEqual((await readdir(outDir, { recursive: true })).sort(), files);

    label = "Changed card";
    const [third, concurrent] = await Promise.all([captureTarget(options), captureTarget(options)]);
    const changed = third.captures[0];
    assert.ok(changed);
    assert.notEqual(changed.manifest.image.sha256, original.manifest.image.sha256);
    assert.notEqual(changed.pngPath, original.pngPath);
    assert.deepEqual(third.captures, concurrent.captures);
    assert.notEqual(await readFile(third.summaryPath, "utf8"), summary);
    assert.equal((await readdir(outDir, { withFileTypes: true })).filter((entry) => entry.isDirectory()).length, 2);
    assert.deepEqual(await readFile(original.pngPath), originalPng);
    assert.deepEqual(await readFile(original.manifestPath), originalManifest);
  });

  test("rejects cross-origin main-frame redirects, even when the chain returns to the dev server", async (t) => {
    const card = '<article data-testid="card">Synthetic card</article>';
    let dev = "";
    const other = await serve(t, (request, response) => {
      if (request.url === "/return") response.writeHead(302, { location: `${dev}/card` }).end();
      else response.writeHead(200, { "content-type": "text/html" }).end(card);
    });
    let destination = `${other}/card`;
    dev = await serve(t, (request, response) => {
      if (request.url === "/card.html") response.writeHead(302, { location: destination }).end();
      else response.writeHead(200, { "content-type": "text/html" }).end(`${card}<iframe src="${other}/frame"></iframe>`);
    });
    const outDir = join(work, "redirect");
    const options = { baseUrl: dev, manifest, outDir, target: "card", viewports: [{ width: 390, height: 844 }] };
    await assert.rejects(captureTarget(options), /navigation must stay on the dev server's origin/);
    destination = `${other}/return`;
    await assert.rejects(captureTarget(options), /navigation must stay on the dev server's origin/);
    await assert.rejects(readFile(join(outDir, "card.target.json")), { code: "ENOENT" });

    destination = "/card";
    assert.equal((await captureTarget(options)).captures.length, 1);
  });

  test("a failed second viewport leaves the published summary, manifests and PNGs intact", async (t) => {
    let rerun = false;
    const dev = await serve(t, (_request, response) => {
      const body = rerun
        ? '<script>if (innerWidth > 600) document.write(\'<article data-testid="card">Changed desktop card</article>\')</script>'
        : '<article data-testid="card">Original card</article>';
      response.writeHead(200, { "content-type": "text/html" }).end(body);
    });
    const outDir = join(work, "rerun");
    const options = { baseUrl: dev, manifest, outDir, target: "card" };
    const first = await captureTarget(options);
    const summary = await readFile(first.summaryPath);
    const files = (await readdir(outDir, { recursive: true })).sort();
    const manifests = await Promise.all(first.captures.map((c) => readFile(c.manifestPath)));

    rerun = true;
    await assert.rejects(captureTarget(options), (e: unknown) => e instanceof SelectorMatchError && e.count === 0);
    assert.deepEqual(await readFile(first.summaryPath), summary);
    for (const [i, c] of first.captures.entries()) {
      assert.equal(sha256(await readFile(c.pngPath)), c.manifest.image.sha256);
      assert.deepEqual(await readFile(c.manifestPath), manifests[i]);
    }
    assert.deepEqual((await readdir(outDir, { recursive: true })).sort(), files);

    const desktop = { width: 1440, height: 900 };
    const next = await captureTarget({ ...options, viewports: [desktop, desktop] });
    assert.equal(next.summaryPath, first.summaryPath);
    assert.notDeepEqual(await readFile(next.summaryPath), summary);
    assert.equal(new Set(next.captures.map((c) => c.pngPath)).size, 2);
    for (const c of next.captures) {
      assert.ok(!first.captures.some((previous) => previous.pngPath === c.pngPath));
      assert.equal(sha256(await readFile(c.pngPath)), c.manifest.image.sha256);
    }
    for (const c of first.captures) {
      assert.equal(sha256(await readFile(c.pngPath)), c.manifest.image.sha256);
    }
  });

  test("returns one PNG of the component per contract viewport", async () => {
    const out = join(work, "card");
    const result = await captureTarget({ baseUrl: origin, manifest, outDir: out, target: "card" });
    assert.equal(result.url, `${origin}/card.html`);
    assert.deepEqual(
      result.captures.map((c) => [c.viewport.width, basename(c.pngPath)]),
      [
        [1440, "card-1440x900.png"],
        [390, "card-390x844.png"],
      ],
    );
    for (const capture of result.captures) {
      const png = decodePng(await readFile(capture.pngPath));
      assert.equal(png.width, capture.manifest.image.width);
      assert.ok(png.width > 0 && png.width <= capture.viewport.width && png.height > 0);
    }
    const summary = JSON.parse(await readFile(result.summaryPath, "utf8")) as {
      kind: string;
      target: unknown;
      captures: { image: { file: string; sha256: string }; manifest: string }[];
    };
    assert.equal(summary.kind, "figmog-shot/target");
    assert.deepEqual(summary.target, MANIFEST.targets[0]);
    assert.equal(summary.captures.length, result.captures.length);
    for (const [i, entry] of summary.captures.entries()) {
      const capture = result.captures[i];
      assert.ok(capture);
      assert.equal(join(out, entry.image.file), capture.pngPath);
      assert.equal(join(out, entry.manifest), capture.manifestPath);
      assert.equal(entry.image.sha256, capture.manifest.image.sha256);
    }
  });

  test("fails on zero and on multiple matches, and on an unknown target", async () => {
    const options = { baseUrl: origin, manifest, outDir: join(work, "x"), viewports: [{ width: 390, height: 844 }] };
    await assert.rejects(
      captureTarget({ ...options, target: "missing" }),
      (e: unknown) => e instanceof SelectorMatchError && e.count === 0,
    );
    await assert.rejects(
      captureTarget({ ...options, target: "tags" }),
      (e: unknown) => e instanceof SelectorMatchError && e.count === 3,
    );
    await assert.rejects(captureTarget({ ...options, target: "nope" }), /no target "nope" \(targets: card, missing, tags\)/);
  });

  test("CLI: figmog-shot target prints the summary path, exits 1 on an ambiguous locator", async () => {
    const run = promisify(execFile);
    const out = join(work, "cli");
    const base = ["--manifest", manifest, "--base-url", origin, "--out", out, "--viewport", "390x844"];
    const { stdout } = await run(process.execPath, [CLI, "target", "--target", "card", ...base]);
    assert.equal(stdout.trim(), join(out, "card.target.json"));
    await assert.rejects(run(process.execPath, [CLI, "target", "--target", "tags", ...base]), (e: unknown) => {
      const error = e as { code?: number; stderr?: string };
      return error.code === 1 && /ambiguous/.test(error.stderr ?? "");
    });
  });
});
