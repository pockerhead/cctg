// Run on CI with headless Chromium. HTTP is loopback-only; Playwright mocks the WS peer.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { mkdir, readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, resolve, sep } from 'node:path';
import { chromium } from 'playwright';

const [root, shots] = process.argv.slice(2).map(p => resolve(p));
if (!root || !shots) throw new Error('usage: node ci/web-smoke.mjs <web-out dir> <screenshot dir>');
const snapshot = await readFile(new URL('./web-smoke-snapshot.json', import.meta.url), 'utf8');
const session = JSON.parse(snapshot).snapshot.slots[0].current_session;
const initialText = 'Synthetic initial answer';
const liveText = 'Synthetic live answer';
const answer = (offset, text) => ({ offset, index: 0, body: { type: 'agent_text', text, answer: true } });
const expectedFrames = ['1:redeem', '2:hello', '2:attach_frontend', '2:read_items', '2:watch'];
const TYPES = {
    '.html': 'text/html; charset=utf-8',
    '.js': 'text/javascript',
    '.wasm': 'application/wasm',
    '.ttf': 'font/ttf',
    '.png': 'image/png',
    '.webmanifest': 'application/manifest+json',
};
const server = createServer(async (request, response) => {
    const { pathname } = new URL(request.url, 'http://localhost');
    const file = resolve(root, `.${pathname === '/' ? '/index.html' : pathname}`);
    if (!file.startsWith(root + sep)) return response.writeHead(403).end();
    try {
        const bytes = await readFile(file);
        response.setHeader('Content-Type', TYPES[extname(file)] ?? 'application/octet-stream');
        response.end(bytes);
    } catch {
        response.writeHead(404).end();
    }
});
await mkdir(shots, { recursive: true });
await new Promise((done, reject) => server.once('error', reject).listen(0, '127.0.0.1', done));
const base = `http://127.0.0.1:${server.address().port}`;
const ws = `${base.replace('http:', 'ws:')}/v1/front`;
const frontendId = 'decafbad';
const secret = `cctgf_${frontendId}_${randomBytes(32).toString('hex')}`;
const code = 'smoke-only';

const runs = [
    { name: 'webgpu', cpu: 'off', args: [
        '--enable-unsafe-webgpu', '--enable-unsafe-swiftshader', '--enable-features=Vulkan',
        '--use-vulkan=swiftshader', '--use-angle=swiftshader', '--use-webgpu-adapter=swiftshader',
        '--ignore-gpu-blocklist',
    ] },
    { name: 'cpu', cpu: 'only', args: [] },
];

try {
    for (const run of runs) {
        const browser = await chromium.launch({ headless: true, args: run.args });
        const errors = [];
        const frames = [];
        let sockets = 0;
        let gpu = false;
        try {
            const page = await browser.newPage({ viewport: { width: 360, height: 760 } });
            page.setDefaultTimeout(60_000);
            page.on('pageerror', e => errors.push(`pageerror: ${e.message}`));
            page.on('console', message => {
                if (message.type() === 'error') errors.push(`console: ${message.text()}`);
                if (message.text() === 'rune-client backend=BrowserWebGpu') gpu = true;
            });
            await page.route('**/*', route => route.request().url().startsWith(`${base}/`)
                ? route.continue() : route.abort());
            await page.routeWebSocket('**/*', socket => {
                if (socket.url() !== ws) {
                    errors.push('Unexpected WebSocket destination');
                    socket.close();
                    return;
                }
                const connection = ++sockets;
                socket.onMessage(data => {
                    try {
                        const msg = JSON.parse(data);
                        const expected = expectedFrames[frames.length];
                        assert.equal(`${connection}:${msg.type}`, expected);
                        assert.equal(msg.v, 1);
                        frames.push(expected);
                        if (msg.type === 'redeem') {
                            assert.ok(msg.code === code && msg.name);
                            socket.send(JSON.stringify({ v: 1, type: 'redeemed', frontend_id: frontendId,
                                secret, name: 'Smoke browser', display_name: 'Fixture owner' }));
                            socket.close({ code: 1000 });
                        } else if (msg.type === 'hello') {
                            assert.ok(msg.secret === secret, 'unexpected synthetic credential');
                        } else if (msg.type === 'attach_frontend') {
                            assert.ok(msg.caps.includes('fleet') && msg.caps.includes('items'));
                            assert.equal(msg.client.name, 'cctg-web');
                            socket.send(JSON.stringify({ v: 1, type: 'attached', caps: ['fleet', 'items'],
                                frontend_id: frontendId, display_name: 'Fixture owner' }));
                            socket.send(snapshot);
                        } else if (msg.type === 'read_items') {
                            assert.equal(msg.session, session);
                            assert.ok(msg.agent == null && msg.at.dir === 'before' && msg.at.to == null);
                            assert.ok(Number.isSafeInteger(msg.req) && msg.req > 0);
                            socket.send(JSON.stringify({ v: 1, type: 'items', req: msg.req,
                                page: { from: 0, to: 20, items: [answer(0, initialText)] } }));
                        } else if (msg.type === 'watch') {
                            assert.equal(msg.session, session);
                            assert.equal(msg.from, 20);
                            socket.send(JSON.stringify({ v: 1, type: 'live', session,
                                page: { from: 20, to: 40, items: [answer(20, liveText)] } }));
                        }
                    } catch (e) {
                        errors.push(`mock peer: ${e.message}`);
                        socket.close();
                    }
                });
            });

            await page.goto(`${base}/?cpu=${run.cpu}`);
            await page.locator('canvas[data-rune-canvas]').waitFor();
            await page.locator('#status').waitFor({ state: 'detached' });
            const mirror = page.locator('[data-rune-a11y]');
            await mirror.getByText('Подключить клиент', { exact: true }).waitFor();
            const linkField = mirror.getByRole('textbox', { name: 'Ссылка подключения', exact: true });
            await linkField.waitFor();
            const box = await linkField.boundingBox();
            assert.ok(box, 'join field has no layout');
            await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
            await page.keyboard.insertText(`cctg://join?v=1&ws=${encodeURIComponent(ws)}&code=${code}`);
            await page.keyboard.press('Enter');

            // On narrow screens these controls are tabs, not simultaneous columns.
            const sessions = mirror.getByRole('button', { name: 'Сессии', exact: true });
            const feed = mirror.getByRole('button', { name: 'Лента', exact: true });
            const dock = mirror.getByRole('button', { name: 'Запросы', exact: true });
            const slot = mirror.getByRole('treeitem', {
                name: '[smoke-host] smoke-folder · Smoke session', exact: true,
            });
            for (const tab of [sessions, feed, dock]) await tab.waitFor();
            await slot.waitFor();
            const feedBox = await feed.boundingBox();
            assert.ok(feedBox, 'feed tab has no layout');
            await page.mouse.click(feedBox.x + feedBox.width / 2, feedBox.y + feedBox.height / 2);
            await slot.waitFor({ state: 'detached' });
            const sessionsBox = await sessions.boundingBox();
            assert.ok(sessionsBox, 'sessions tab has no layout');
            await page.mouse.click(sessionsBox.x + sessionsBox.width / 2, sessionsBox.y + sessionsBox.height / 2);
            await slot.waitFor();
            const slotBox = await slot.boundingBox();
            assert.ok(slotBox, 'slot has no layout');
            await page.mouse.click(slotBox.x + slotBox.width / 2, slotBox.y + slotBox.height / 2);
            await mirror.getByText(initialText, { exact: true }).waitFor();
            await mirror.getByText(liveText, { exact: true }).waitFor();
            await page.screenshot({ path: resolve(shots, `${run.name}.png`) });
            assert.equal(sockets, 2);
            assert.deepEqual(frames, expectedFrames);
            if (run.name === 'webgpu') assert.ok(gpu, 'expected the WebGPU renderer');
            assert.deepEqual(errors, []);
            console.log(`${run.name}: join, attach, snapshot, narrow tabs, initial and live feed passed`);
        } catch (error) {
            throw new Error(`${run.name}: ${error.message}\nframes: ${frames.join(', ')}\n${errors.join('\n')}`);
        } finally {
            await browser.close();
        }
    }
} finally {
    server.close();
}
