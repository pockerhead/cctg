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
const { prompt, tools, initial: initialText, live: liveText, long, fullText } = JSON.parse(
    await readFile(new URL('./web-smoke-items.json', import.meta.url), 'utf8'),
);
const uiPrefs = 'cctg-ui-view-v2';
const agentText = (offset, text, answer) => ({ offset, index: 0, body: { type: 'agent_text', text, answer } });
const initialItems = [{ offset: 0, index: 0, body: { type: 'user_message', text: prompt, origin: 'terminal' } }, ...tools, agentText(10, initialText, true)];
const longOffset = 15;
const paragraphs = Array.from({ length: long.repetitions }, (_, i) => `Абзац ${i + 1}. ${long.paragraph}`);
const longItem = ({ start, end, answer }) => agentText(longOffset, [start, ...paragraphs,
    '```text\nnotes/index-v2.md -> notes/reading-position.md\n```', end,
].join('\n\n'), answer);
const attachedFrames = ['1:redeem', '2:hello', '2:attach_frontend'];
const sessionFrames = [...attachedFrames, '2:read_items', '2:watch'];
const reattachFrames = ['3:hello', '3:attach_frontend'];
const scenes = [
    { name: 'desk-fleet', width: 1440, height: 900 },
    { name: 'desk-session', width: 1440, height: 900, slot: 2, title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок' },
    { name: 'mob-fleet', width: 390, height: 844 },
    { name: 'mob-session', width: 390, height: 844, slot: 1, title: '[atlas] notebook · Навигация в заметках', request: 'Как сохранить место в длинной заметке?' },
    { name: 'mob-perm', width: 390, height: 844, slot: 2, title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок' },
];
const mobileSession = scenes.find(scene => scene.name === 'mob-session');
scenes.push(
    { ...mobileSession, name: 'mob-long-answer', long: { ...long, answer: true } },
    { ...mobileSession, name: 'mob-long-text', long: { ...fullText, answer: false }, reload: true },
    { ...mobileSession, name: 'mob-storage-denied', long: { ...fullText, answer: false }, denyStorage: true },
);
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

async function capture(page, path, scene, surface) {
    await page.mouse.move(-10, -10);
    await page.evaluate(async () => {
        await document.fonts.ready;
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    });
    // cpu=only draws into the 2D canvas under the WebGPU one, which stays unsized.
    assert.deepEqual(await page.evaluate(selector => {
        const canvas = document.querySelector(selector);
        return [innerWidth, innerHeight, devicePixelRatio, canvas.width, canvas.height];
    }, surface), [scene.width, scene.height, 1, scene.width, scene.height]);
    const image = await page.screenshot({ path });
    assert.deepEqual([image.readUInt32BE(16), image.readUInt32BE(20)], [scene.width, scene.height]);
    return image;
}

// Rune mirrors each scroll viewport with a clipped parent and translated content.
const scrollContent = '[data-rune-scroll-content]';
const translation = outer => outer.evaluate(el => new DOMMatrixReadOnly(el.style.transform || undefined).m42);
async function wheelIn(page, outer, deltaY) {
    const point = await outer.evaluate(el => {
        const view = el.parentElement.getBoundingClientRect();
        return [view.left + view.width / 2, view.top + view.height / 2];
    });
    await page.mouse.move(...point);
    await page.mouse.wheel(0, deltaY);
}

// Used inside the browser; require the exact same outer scroller, not just a mounted node.
function visibleParagraph({ outer, marker, selector, expectedTop, beforeY }) {
    const view = outer.parentElement?.getBoundingClientRect();
    if (!view || (beforeY !== undefined && new DOMMatrixReadOnly(outer.style.transform || undefined).m42 >= beforeY)) return false;
    for (const el of outer.querySelectorAll('p')) {
        if (el.textContent !== marker || el.closest(selector) !== outer) continue;
        const rect = el.getBoundingClientRect();
        const top = rect.top - view.top;
        if (rect.height > 0 && top >= 0 && rect.bottom <= view.bottom &&
            (expectedTop === undefined || Math.abs(top - expectedTop) <= 2)) return { top };
    }
    return false;
}

async function checkLongAnswer(page, mirror, shot, item) {
    const live = mirror.getByText(liveText, { exact: true });
    const outer = await live.evaluateHandle((el, selector) => el.closest(selector), scrollContent);
    assert.ok(outer.asElement(), 'live answer has no conversation scroller');
    const args = { outer, selector: scrollContent };
    await wheelIn(page, outer, -100_000);
    await page.waitForFunction(visibleParagraph, { ...args, marker: item.start });
    await page.waitForFunction(visibleParagraph, { ...args, marker: initialText });
    const end = mirror.getByText(item.end, { exact: true });
    await end.waitFor({ state: 'attached' });
    assert.ok(await end.evaluate((el, { outer, selector }) => {
        const view = outer.parentElement.getBoundingClientRect();
        return el.closest(selector) === outer && el.getBoundingClientRect().top >= view.bottom;
    }, args), 'end marker must start below the conversation viewport');
    const beforeY = await translation(outer);
    const before = await shot('-before');

    await wheelIn(page, outer, 100_000);
    await page.waitForFunction(visibleParagraph, { ...args, marker: item.end, beforeY });
    // The geometry uses the mirror. The PNG pair is for visual inspection of the rasterized marker.
    const after = await shot('-after');
    assert.ok(!before.equals(after), 'canvas did not change after scrolling to the end marker');
    await live.waitFor();
    return outer;
}

async function saveMidAnswer(page, mirror, outer, scene, session) {
    const marker = paragraphs[Math.floor(paragraphs.length / 2)];
    const paragraph = mirror.getByText(marker, { exact: true });
    const delta = await paragraph.evaluate((el, outer) => {
        const view = outer.parentElement.getBoundingClientRect();
        return el.getBoundingClientRect().top - (view.top + view.height / 4);
    }, outer);
    assert.ok(delta < -300, 'midpoint must be distinctly above the tail');
    await wheelIn(page, outer, delta);
    const position = await page.waitForFunction(({ key, offset }) => {
        const data = JSON.parse(localStorage.getItem(key));
        const pos = data?.view_v2?.position;
        return Array.isArray(pos) && pos[0] === offset && pos[1] === 0 && pos[2] > 0 ? data : false;
    }, { key: uiPrefs, offset: longOffset });
    const saved = await position.jsonValue();
    assert.equal(saved.detail, 'full');
    assert.equal(saved.view_v2.detail, 'full');
    assert.equal(saved.view_v2.slot, scene.slot);
    assert.deepEqual(saved.view_v2.feed, [session, null]);
    const location = await page.waitForFunction(visibleParagraph, { outer, marker, selector: scrollContent });
    return { marker, expectedTop: (await location.jsonValue()).top };
}

async function checkSearchIme(page, mirror, search, click, scene) {
    const original = mirror.getByRole('treeitem', { name: /Обновление индекса/ });
    const match = mirror.getByRole('treeitem', { name: scene.title, exact: true });
    await click(search);
    // Rune edits through one hidden textarea and names it after the focused field
    // (bridge.js focusA11y), so the search field's focus shows its own label, not
    // the default 'Text input'.
    await page.waitForFunction(() => {
        const el = document.activeElement;
        return el instanceof HTMLTextAreaElement && el.getAttribute('aria-label') === 'Поиск сессий';
    });
    const cdp = await page.context().newCDPSession(page);
    try {
        const text = 'Навигация';
        await cdp.send('Input.imeSetComposition', { text, selectionStart: text.length, selectionEnd: text.length });
        await page.waitForFunction(text => document.activeElement?.value === text, text);
        assert.equal(await original.count(), 1, 'uncommitted IME text must not filter Fleet');
        await cdp.send('Input.insertText', { text });
        await original.waitFor({ state: 'detached' });
        await match.waitFor();
        await page.keyboard.press('ControlOrMeta+a');
        await page.keyboard.press('Backspace');
        await original.waitFor();
    } finally {
        await cdp.detach();
    }
}

try {
    for (const run of runs) for (const scene of scenes) {
        const firstFrames = scene.slot ? sessionFrames : attachedFrames;
        const expectedFrames = [...firstFrames,
            ...(scene.reload || scene.denyStorage ? [...reattachFrames, '3:read_items', '3:watch'] : []),
        ];
        const session = scene.slot ? slots[scene.slot - 1].current_session : null;
        const items = scene.long ? [...initialItems, longItem(scene.long)] : initialItems;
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
            if (scene.denyStorage) {
                // Deny only the UI preference record; credentials still let the new runtime attach.
                await page.addInitScript(key => {
                    for (const method of ['getItem', 'setItem']) {
                        const original = Storage.prototype[method];
                        Storage.prototype[method] = function (name, ...args) {
                            if (name === key) {
                                const counter = `denied-${method}`;
                                document.documentElement.setAttribute(counter,
                                    Number(document.documentElement.getAttribute(counter)) + 1);
                                throw new DOMException('Smoke UI storage denied', 'SecurityError');
                            }
                            return original.call(this, name, ...args);
                        };
                    }
                }, uiPrefs);
            }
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
                                page: { from: 0, to: 20, items } }));
                        } else if (msg.type === 'watch') {
                            assert.equal(msg.session, session);
                            assert.equal(msg.from, 20);
                            socket.send(JSON.stringify({ v: 1, type: 'live', session,
                                page: { from: 20, to: 40, items: [agentText(20, liveText, true)] } }));
                        }
                    } catch (e) {
                        errors.push(`mock peer: ${e.message}`);
                        socket.close();
                    }
                });
            });

            const ready = async () => {
                await page.locator('canvas[data-rune-canvas]').waitFor();
                await page.locator('#status').waitFor({ state: 'detached' });
            };
            const checkRenderer = () => assert.equal(gpu, run.name === 'webgpu', 'unexpected browser renderer');
            await page.goto(`${base}/?cpu=${run.cpu}`);
            await ready();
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
            const indexer = mirror.getByRole('treeitem', { name: /Обновление индекса/ });
            const waitFleet = async () => {
                await fleet.waitFor();
                await search.waitFor();
                await indexer.waitFor();
            };
            await waitFleet();
            assert.deepEqual(frames, attachedFrames, 'fresh Fleet must not open a feed');
            if (scene.reload) await checkSearchIme(page, mirror, search, click, scene);

            const live = mirror.getByText(liveText, { exact: true });
            const selectSession = () => click(mirror.getByRole('treeitem', { name: scene.title, exact: true }));
            const waitSession = async ({ waitLive = true } = {}) => {
                await footer.waitFor();
                await mirror.getByText(scene.request, { exact: true }).waitFor();
                if (waitLive) await live.waitFor();
            };
            const shot = (suffix = '') => capture(page, resolve(shots, `${run.name}-${scene.name}${suffix}.png`), scene,
                run.name === 'cpu' ? 'canvas[data-rune-cpu]' : 'canvas[data-rune-canvas]');
            if (scene.slot) {
                await selectSession();
                await waitSession();
                const start = scene.long && mirror.getByText(scene.long.start, { exact: true });
                const end = scene.long && mirror.getByText(scene.long.end, { exact: true });
                if (scene.long?.answer === false) {
                    assert.equal(await start.count(), 0, 'Brief must not render the Full-only start marker');
                    assert.equal(await end.count(), 0, 'Brief must not render the Full-only end marker');
                }
                const deniedWrites = async () => Number(await page.locator('html').getAttribute('denied-setItem'));
                const writesBeforeFull = scene.denyStorage ? await deniedWrites() : 0;
                if (scene.long?.answer !== true) {
                    await click(mirror.getByRole('button', { name: 'Full', exact: true }));
                    if (!scene.denyStorage) {
                        await page.waitForFunction(key => JSON.parse(localStorage.getItem(key))?.detail === 'full', uiPrefs);
                    }
                }
                if (scene.denyStorage) {
                    await end.waitFor({ state: 'attached' });
                    assert.ok(await deniedWrites() > writesBeforeFull,
                        'Full must work despite a failed UI preference write');
                } else if (scene.long) {
                    const outer = await checkLongAnswer(page, mirror, shot, scene.long);
                    if (scene.reload) {
                        const position = await saveMidAnswer(page, mirror, outer, scene, session);
                        await shot('-before-reload');
                        await outer.dispose();
                        checkRenderer();
                        gpu = false;
                        await page.reload();
                        await ready();
                        await waitSession({ waitLive: false }); // The tail may be unmounted at the restored position.
                        const restored = await mirror.getByText(position.marker, { exact: true })
                            .evaluateHandle((el, selector) => el.closest(selector), scrollContent);
                        assert.ok(restored.asElement(), 'restored feed has no conversation scroller');
                        await page.waitForFunction(visibleParagraph, { outer: restored, selector: scrollContent, ...position });
                        await shot('-after-reload');
                        await restored.dispose();
                    } else {
                        await outer.dispose();
                    }
                } else {
                    await mirror.getByText(initialText, { exact: true }).waitFor();
                    await shot();
                }
                if (scene.denyStorage) {
                    checkRenderer();
                    gpu = false;
                    await page.reload();
                    await ready();
                    await waitFleet();
                    assert.ok(Number(await page.locator('html').getAttribute('denied-getItem')) > 0);
                    assert.deepEqual(frames, [...sessionFrames, ...reattachFrames], 'denied storage must not restore a feed');
                    await selectSession();
                    await waitSession();
                    assert.equal(await end.count(), 0, 'denied storage must not restore Full');
                }
                await click(mirror.getByRole('button', { name: scene.width < 760 ? 'Назад' : 'Fleet', exact: true }));
                await footer.waitFor({ state: 'detached' });
                await search.waitFor();
            } else {
                await shot();
            }
            assert.equal(sockets, scene.reload || scene.denyStorage ? 3 : 2);
            assert.deepEqual(frames, expectedFrames);
            checkRenderer();
            assert.deepEqual(errors, []);
            console.log(`${run.name}/${scene.name}: exact viewport, renderer and read-only frames`);
        } catch (error) {
            throw new Error(`${run.name}/${scene.name}: ${error.message}\nframes: ${frames.join(', ')}\n${errors.join('\n')}`);
        } finally {
            await browser.close();
        }
    }
} finally {
    server.close();
}
