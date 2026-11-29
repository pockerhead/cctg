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
const slots = JSON.parse(snapshot).snapshot.slots;
const { prompt, tools, initial: initialText, live: liveText, long } = JSON.parse(
    await readFile(new URL('./web-smoke-items.json', import.meta.url), 'utf8'),
);
const answer = (offset, text) => ({ offset, index: 0, body: { type: 'agent_text', text, answer: true } });
const initialItems = [{ offset: 0, index: 0, body: { type: 'user_message', text: prompt, origin: 'terminal' } }, ...tools, answer(10, initialText)];
const longAnswer = answer(15, [long.start,
    ...Array.from({ length: long.repetitions }, (_, i) => `Абзац ${i + 1}. ${long.paragraph}`),
    '```text\nnotes/index-v2.md -> notes/reading-position.md\n```', long.end,
].join('\n\n'));
const attachedFrames = ['1:redeem', '2:hello', '2:attach_frontend'];
const sessionFrames = [...attachedFrames, '2:read_items', '2:watch'];
const scenes = [
    { name: 'desk-fleet', width: 1440, height: 900 },
    { name: 'desk-session', width: 1440, height: 900, slot: 2, title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок' },
    { name: 'mob-fleet', width: 390, height: 844 },
    { name: 'mob-session', width: 390, height: 844, slot: 1, title: '[atlas] notebook · Навигация в заметках', request: 'Как сохранить место в длинной заметке?' },
    { name: 'mob-perm', width: 390, height: 844, slot: 2, title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок' },
];
const longScene = { ...scenes.find(scene => scene.name === 'mob-session'), name: 'mob-long-answer', longAnswer: true };
scenes.push(longScene);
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

async function capture(page, path, scene) {
    await page.mouse.move(-10, -10);
    await page.evaluate(async () => {
        await document.fonts.ready;
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    });
    assert.deepEqual(await page.evaluate(() => {
        const canvas = document.querySelector('canvas[data-rune-canvas]');
        return [innerWidth, innerHeight, devicePixelRatio, canvas.width, canvas.height];
    }), [scene.width, scene.height, 1, scene.width, scene.height]);
    const image = await page.screenshot({ path });
    assert.deepEqual([image.readUInt32BE(16), image.readUInt32BE(20)], [scene.width, scene.height]);
    return image;
}

async function checkLongAnswer(page, mirror, shot) {
    await page.keyboard.press('Home');
    const start = mirror.getByText(long.start, { exact: true });
    const short = mirror.getByText(initialText, { exact: true });
    await start.waitFor();
    await short.waitFor();
    const startBox = await start.boundingBox();
    assert.ok(startBox?.width && startBox?.height, 'long answer has no start layout');

    // Rune mirrors each scroll viewport with a clipped parent and a translated content layer.
    // Use the short row as the outer scroll reference; a tall row must not introduce another one.
    const selector = '[data-rune-scroll-content]';
    const outer = await short.evaluateHandle((el, selector) => el.closest(selector), selector);
    assert.ok(outer.asElement(), 'short answer has no conversation scroller');
    assert.ok(await start.evaluate((el, { outer, selector }) => {
        const view = outer.parentElement.getBoundingClientRect();
        const rect = el.getBoundingClientRect();
        return el.closest(selector) === outer && rect.top >= view.top && rect.bottom <= view.bottom;
    }, { outer, selector }), 'long answer must start fully visible inside the same conversation scroller');

    const end = mirror.getByText(long.end, { exact: true });
    await end.waitFor({ state: 'attached' });
    assert.ok(await end.evaluate((el, { outer, selector }) => {
        const view = outer.parentElement.getBoundingClientRect();
        return el.closest(selector) === outer && el.getBoundingClientRect().top >= view.bottom;
    }, { outer, selector }), 'end marker must start below the conversation viewport');
    const beforeY = await outer.evaluate(el => new DOMMatrixReadOnly(el.style.transform || undefined).m42);
    const before = await shot('-before');

    await page.mouse.move(startBox.x + startBox.width / 2, startBox.y + startBox.height / 2);
    await page.mouse.wheel(0, 5000);
    await page.waitForFunction(({ outer, selector, marker, beforeY }) => {
        const view = outer.parentElement?.getBoundingClientRect();
        if (!view || new DOMMatrixReadOnly(outer.style.transform || undefined).m42 >= beforeY) return false;
        return Array.from(outer.querySelectorAll('p')).some(el => {
            if (el.textContent !== marker || el.closest(selector) !== outer) return false;
            const rect = el.getBoundingClientRect();
            return rect.height > 0 && rect.top >= view.top && rect.bottom <= view.bottom;
        });
    }, { outer, selector, marker: long.end, beforeY });
    // The geometry uses the mirror. The PNG pair is for visual inspection of the rasterized marker.
    const after = await shot('-after');
    assert.ok(!before.equals(after), 'canvas did not change after scrolling to the end marker');
    await outer.dispose();
    await mirror.getByText(liveText, { exact: true }).waitFor();
}

try {
    for (const run of runs) for (const scene of scenes) {
        const expectedFrames = scene.slot ? sessionFrames : attachedFrames;
        const session = scene.slot ? slots[scene.slot - 1].current_session : null;
        const browser = await chromium.launch({ headless: true, args: run.args });
        const errors = [];
        const frames = [];
        let sockets = 0;
        let gpu = false;
        try {
            const page = await browser.newPage({
                viewport: { width: scene.width, height: scene.height }, deviceScaleFactor: 1,
                colorScheme: 'dark', reducedMotion: 'reduce', serviceWorkers: 'block',
            });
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
                                page: { from: 0, to: 20, items: scene.longAnswer ? [...initialItems, longAnswer] : initialItems } }));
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

            const fleet = mirror.getByText('Fleet', { exact: true }).last();
            const search = mirror.getByRole('textbox', { name: 'Поиск сессий', exact: true });
            const footer = mirror.getByText('Ответить можно в Telegram', { exact: true });
            const click = async target => {
                await target.waitFor();
                const bounds = await target.boundingBox();
                assert.ok(bounds?.width && bounds?.height, 'interactive surface has no layout');
                await page.mouse.click(bounds.x + bounds.width / 2, bounds.y + bounds.height / 2);
            };
            await fleet.waitFor();
            await search.waitFor();
            await mirror.getByRole('treeitem', { name: /Обновление индекса/ }).waitFor();
            assert.deepEqual(frames, attachedFrames, 'fresh Fleet must not open a feed');

            if (scene.slot) {
                await click(mirror.getByRole('treeitem', { name: scene.title, exact: true }));
                await footer.waitFor();
                const live = mirror.getByText(liveText, { exact: true });
                if (scene.longAnswer) {
                    await mirror.getByText(long.start, { exact: true }).or(live).first().waitFor();
                } else {
                    await mirror.getByText(initialText, { exact: true }).waitFor();
                    await live.waitFor();
                }
                await mirror.getByText(scene.request, { exact: true }).waitFor();
            }
            const shot = (suffix = '') => capture(page, resolve(shots, `${run.name}-${scene.name}${suffix}.png`), scene);
            if (scene.longAnswer) await checkLongAnswer(page, mirror, shot);
            else await shot();
            if (scene.slot) {
                await click(mirror.getByRole('button', { name: scene.width < 760 ? 'Назад' : 'Fleet', exact: true }));
                await footer.waitFor({ state: 'detached' });
                await search.waitFor();
            }
            assert.equal(sockets, 2);
            assert.deepEqual(frames, expectedFrames);
            if (run.name === 'webgpu') assert.ok(gpu, 'expected the WebGPU renderer');
            else assert.ok(!gpu, 'forced CPU smoke unexpectedly selected WebGPU');
            assert.deepEqual(errors, []);
            console.log(`${run.name}/${scene.name}: fresh Fleet${scene.slot ? ', Session, live items, Back' : ''}; exact viewport and read-only frames`);
        } catch (error) {
            throw new Error(`${run.name}/${scene.name}: ${error.message}\nframes: ${frames.join(', ')}\n${errors.join('\n')}`);
        } finally {
            await browser.close();
        }
    }
} finally {
    server.close();
}
