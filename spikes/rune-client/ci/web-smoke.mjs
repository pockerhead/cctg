// Browser smoke of the spike's web build (plan step 10, job web-smoke). Runs on the GitHub
// runner only (Q5): `node ci/web-smoke.mjs <web-out dir> <screenshot dir>`.
// Two runs on headless Chromium, both with ?cpu=off (under CpuFirst::Auto rune rejects
// SwiftShader and stays on its CPU canvas, which would prove nothing):
//   webgpu: SwiftShader WebGPU, flags as in rune's scripts/web-smoke.mjs, expects BrowserWebGpu;
//   webgl2: no WebGPU flag and navigator.gpu deleted, expects rune's WebGL2 fallback (Gl);
//           it also opens ?scene=list-5000 (the U5 list) and expects lib.rs's scene line.
// Each waits for canvas[data-rune-canvas] and the stage's "rune-client backend=" console line,
// and fails on any page error or console error.
import { mkdir, readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, resolve, sep } from 'node:path';
import { chromium } from 'playwright';

const [root, shots] = process.argv.slice(2).map(p => resolve(p));
if (!root || !shots) throw new Error('usage: node ci/web-smoke.mjs <web-out dir> <screenshot dir>');

const LINUX_WEBGPU_ARGS = [
    '--enable-unsafe-webgpu',
    '--enable-unsafe-swiftshader',
    '--enable-features=Vulkan',
    '--use-vulkan=swiftshader',
    '--use-angle=swiftshader',
    '--use-webgpu-adapter=swiftshader',
    '--ignore-gpu-blocklist',
];
const TYPES = {
    '.html': 'text/html; charset=utf-8',
    '.js': 'text/javascript',
    '.wasm': 'application/wasm',
    '.ttf': 'font/ttf',
};

const server = createServer(async (request, response) => {
    const path = new URL(request.url, 'http://localhost').pathname;
    const file = resolve(join(root, path === '/' ? 'index.html' : path));
    if (file !== root && !file.startsWith(root + sep)) return response.writeHead(403).end();
    try {
        const bytes = await readFile(file);
        response.setHeader('Content-Type', TYPES[extname(file)] ?? 'application/octet-stream');
        response.end(bytes);
    } catch {
        response.writeHead(404).end();
    }
});
await new Promise(done => server.listen(0, '127.0.0.1', done));
const base = `http://127.0.0.1:${server.address().port}`;
await mkdir(shots, { recursive: true });

const RUNS = [
    { name: 'webgpu', args: LINUX_WEBGPU_ARGS, deleteGpu: false, backend: 'BrowserWebGpu', query: '?cpu=off' },
    { name: 'webgl2', args: ['--use-angle=swiftshader', '--ignore-gpu-blocklist'], deleteGpu: true, backend: 'Gl', query: '?cpu=off&scene=list-5000', scene: 'list-5000' },
];

let failed = false;
for (const run of RUNS) {
    const browser = await chromium.launch({ headless: true, args: run.args });
    const errors = [];
    const backends = [];
    const scenes = [];
    try {
        const page = await browser.newPage({ viewport: { width: 390, height: 760 }, deviceScaleFactor: 2 });
        page.on('pageerror', e => errors.push(`pageerror: ${e.message}`));
        page.on('console', m => {
            const line = m.text();
            if (m.type() === 'error') errors.push(`console: ${line}`);
            const hit = /rune-client backend=(\S+)/.exec(line);
            if (hit) backends.push(hit[1]);
            const scene = /rune-client scene=(\S+)/.exec(line);
            if (scene) scenes.push(scene[1]);
        });
        if (run.deleteGpu) await page.addInitScript(() => { delete Navigator.prototype.gpu; });
        await page.goto(`${base}/${run.query}`);
        await page.locator('canvas[data-rune-canvas]').waitFor({ timeout: 60000 });
        await page.waitForFunction(() => !document.querySelector('#status'), null, { timeout: 60000 });
        const until = Date.now() + 60000;
        while (!backends.length && Date.now() < until) await page.waitForTimeout(250);
        await page.waitForTimeout(1000);
        await page.screenshot({ path: join(shots, `${run.name}.png`) });
        const ok = errors.length === 0 && backends.includes(run.backend) && (!run.scene || scenes.includes(run.scene));
        console.log(JSON.stringify({ run: run.name, ok, expected: run.backend, backends, scene: run.scene, scenes, errors }));
        failed ||= !ok;
    } catch (e) {
        console.log(JSON.stringify({ run: run.name, ok: false, backends, errors, exception: String(e) }));
        failed = true;
    } finally {
        await browser.close();
    }
}
server.close();
process.exit(failed ? 1 : 0);
