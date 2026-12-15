// Run on CI with headless Chromium. HTTP is loopback-only; Playwright mocks the WS peer.
import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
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
// TASK-128: a synthetic attachment for the browser download scene.
const ATTACHMENT_BODY = Buffer.from('# Browser report\n\nsynthetic attachment bytes\n', 'utf8');
const ATTACHMENT_SHA = createHash('sha256').update(ATTACHMENT_BODY).digest('hex');
const ATTACHMENT_ID = '0123456789abcdef0123456789abcdef';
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
    { name: 'mob-unread', width: 390, height: 844, slot: 2, unread: true,
        title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок',
        caps: ['fleet', 'items', 'actions', 'unread', 'telegram_delivery'] },
    // TASK-113: clipboard image paste. The only scene with the actions/files
    // caps, so the composer mounts; the mock peer paces one upload.
    { name: 'desk-paste', width: 1440, height: 900, slot: 2, title: '[atlas] indexer · Обновление индекса',
        request: 'Обновить индекс заметок', paste: true, caps: ['fleet', 'items', 'actions', 'files'] },
    // TASK-128: one downloadable attachment; the mock peer answers the watch
    // and the read, and Playwright captures the real browser download.
    { name: 'desk-attachments', width: 1440, height: 900, slot: 2,
        title: '[atlas] indexer · Обновление индекса', request: 'Обновить индекс заметок',
        attachment: true, caps: ['fleet', 'items', 'attachments'] },
);
// Preserve the original wire cursor verbatim. Never round-trip a Rust u64
// through Number, even though today's synthetic cursor is small.
const grouped = snapshot.replace(/"current_session": "[^"]+"/g, field => {
    const group = slots.slice(0, 2).some(slot => field.includes(slot.current_session));
    return `${field}, "domain":${group ? '{"key":"a","title":"Atlas"}' : '{"key":"b","title":"Birch"}'}`;
});
const generation = '9007199254740997';
function deliveryFrame(recovered) {
    const epoch = /"epoch":\s*(\d+)/.exec(snapshot)[1];
    const rows = [{key: 'opaque', label: 'Личный чат', state: recovered ? 'recovered' : 'telegram',
        remaining_ms: recovered ? 0 : 1500, backlog: 0}];
    return `{"v":1,"type":"telegram_delivery","epoch":${epoch},"revision":${recovered ? 2 : 1},"destinations":${JSON.stringify(rows)}}`;
}
function unreadFrame(read) {
    const cursor = /"cursor":\s*(\{[^}]+\})/.exec(snapshot)[1];
    const topics = slots.map(({slot, current_session}, i) => {
        const count = [3, read ? 0 : 2, 4][i] ?? 0;
        const bounds = count ? `,"first":{"offset":10,"index":0},"last":{"offset":20,"index":0}` : '';
        return `{"slot":${slot},"session":"${current_session}","generation":${generation},"state":"fresh","count":${count}${bounds}}`;
    });
    return `{"v":1,"type":"unread","cursor":${cursor},"revision":${read ? 2 : 1},"topics":[${topics}]}`;
}
function attachmentFrame(req, session) {
    const cursor = /"cursor":\s*(\{[^}]+\})/.exec(snapshot)[1];
    const entry = {
        id: ATTACHMENT_ID, index: 0, name: 'report.md', size: ATTACHMENT_BODY.length,
        caption: 'synthetic <img src=x onerror="window.__xss=true"> caption',
        kind: 'document', sha256: ATTACHMENT_SHA, available: true, remaining_ms: 600000,
        telegram: 'confirmed',
    };
    return `{"v":1,"type":"attachments","req":${req},"cursor":${cursor},"revision":1,"session":${JSON.stringify(session)},"entries":[${JSON.stringify(entry)}]}`;
}
const rejected = '/sample\nвторая строка';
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
// A real 1x1 PNG for the paste scene (TASK-113).
const PASTE_PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==';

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
        // Selecting a session with attachments syncs the attachment watch
        // right after the feed's read and before its live watch.
        const firstFrames = scene.attachment
            ? [...attachedFrames, '2:read_items', '2:watch_attachments', '2:watch']
            : scene.slot ? sessionFrames : attachedFrames;
        const expectedFrames = [...firstFrames,
            ...(scene.reload || scene.denyStorage ? [...reattachFrames, '3:read_items', '3:watch'] : []),
            // The paste scene opens a second live root mid-scene (review A1);
            // the first feed stays watched in the LRU, so the switch is one
            // read_items + watch pair and the switch back is silent.
            ...(scene.unread ? ['2:viewed', '2:submit', '2:submit'] : []),
            ...(scene.paste ? ['2:read_items', '2:watch', '2:file_start', '2:file_chunk'] : []),
            ...(scene.attachment ? ['2:read_attachment', '2:unwatch_attachments'] : []),
        ];
        const session = scene.slot ? slots[scene.slot - 1].current_session : null;
        // The sessions the scene's read_items/watch pairs belong to, in
        // order: the paste scene opens a second live root mid-scene (review
        // A1); a reload re-opens the same session. Extra pairs (a reload
        // after the switch) stay on the last listed session.
        const feedSessions = scene.paste ? [session, slots[0].current_session] : [session];
        let feed = -1;
        const feedSession = () => feedSessions[Math.min(feed, feedSessions.length - 1)];
        const items = scene.unread ? [agentText(10, 'Первый ответ', true)] :
            scene.long ? [...initialItems, longItem(scene.long)] : initialItems;
        let allowViewed = false;
        let submitted = 0;
        const browser = await chromium.launch({ headless: true, args: run.args });
        const errors = [];
        const frames = [];
        let sockets = 0;
        let gpu = false;
        // The paste scene's one upload, captured by the mock peer.
        let upload = null;
        let attachmentWatchReq = null;
        let mainNavigations = 0;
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
            page.on('framenavigated', frame => {
                if (frame === page.mainFrame()) mainNavigations += 1;
            });
            page.on('request', request => {
                const url = request.url();
                if (url.startsWith('data:') ||
                    (url.includes('://') && !url.startsWith(base) && !url.startsWith('blob:'))) {
                    errors.push(`unexpected request: ${url}`);
                }
            });
            if (scene.attachment) {
                await page.addInitScript(() => {
                    window.__objectUrls = { created: [], revoked: [] };
                    window.__xss = false;
                    const create = URL.createObjectURL.bind(URL);
                    const revoke = URL.revokeObjectURL.bind(URL);
                    URL.createObjectURL = blob => {
                        const url = create(blob);
                        window.__objectUrls.created.push({ url, size: blob.size, type: blob.type });
                        return url;
                    };
                    URL.revokeObjectURL = url => {
                        window.__objectUrls.revoked.push(url);
                        revoke(url);
                    };
                });
            }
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
                            socket.send(JSON.stringify({ v: 1, type: 'attached',
                                caps: scene.caps ?? ['fleet', 'items'],
                                frontend_id: frontendId, display_name: 'Fixture owner' }));
                            if (scene.unread) {
                                assert.ok(msg.caps.includes('unread'));
                                socket.send(grouped);
                                socket.send(unreadFrame(false));
                                assert.ok(msg.caps.includes('telegram_delivery'));
                                socket.send(deliveryFrame(false));
                            } else socket.send(snapshot);
                        } else if (msg.type === 'viewed') {
                            assert.ok(scene.unread && allowViewed, 'no receipts while in the background');
                            assert.equal(msg.session, session);
                            assert.equal(msg.slot, 2);
                            assert.equal(/"generation":(\d+)/.exec(data)?.[1], generation);
                            assert.deepEqual([...String(data).matchAll(/"offset":(\d+)/g)].map(m => m[1]), ['10', '20']);
                            socket.send(unreadFrame(true));
                            socket.send(deliveryFrame(true));
                        } else if (msg.type === 'submit') {
                            assert.ok(scene.unread);
                            const op = /"op":(\d+)/.exec(data)?.[1];
                            assert.ok(op && msg.echo);
                            assert.equal(msg.session, session);
                            if (++submitted === 1) {
                                assert.equal(msg.text, rejected);
                                socket.send(`{"v":1,"type":"action_ack","op":${op},"outcome":{"refused":{"kind":"busy","notice":"Команда отклонена"}}}`);
                            } else {
                                assert.equal(msg.text, 'другой запрос');
                                socket.send(`{"v":1,"type":"action_ack","op":${op},"outcome":"accepted"}`);
                                const user = {offset: 40, index: 0, body: {type: 'user_message', origin: 'channel', text: msg.text, echo: msg.echo}};
                                socket.send(JSON.stringify({v: 1, type: 'live', session,
                                    page: {from: 40, to: 60, items: [user, agentText(50, 'Новый ответ', true)]}}));
                            }
                        } else if (msg.type === 'read_items') {
                            feed += 1;
                            assert.equal(msg.session, feedSession());
                            assert.ok(msg.agent == null && msg.at.dir === 'before' && msg.at.to == null);
                            assert.ok(Number.isSafeInteger(msg.req) && msg.req > 0);
                            socket.send(JSON.stringify({ v: 1, type: 'items', req: msg.req,
                                page: { from: 0, to: 20, items } }));
                        } else if (msg.type === 'watch') {
                            assert.equal(msg.session, feedSession());
                            assert.equal(msg.from, 20);
                            socket.send(JSON.stringify({ v: 1, type: 'live', session: msg.session,
                                page: { from: 20, to: 40, items: [agentText(20, liveText, true)] } }));
                        } else if (msg.type === 'watch_attachments') {
                            assert.ok(scene.attachment, 'an unexpected attachment watch');
                            assert.equal(msg.session, session);
                            // req is a u64 from the client's random seed:
                            // echo its raw digits, never the rounded Number.
                            const rawReq = /"req":(\d+)/.exec(data)?.[1];
                            assert.ok(rawReq, 'watch_attachments carries req');
                            attachmentWatchReq = rawReq;
                            socket.send(attachmentFrame(rawReq, session));
                        } else if (msg.type === 'read_attachment') {
                            assert.ok(scene.attachment, 'an unexpected attachment read');
                            assert.equal(msg.session, session);
                            assert.equal(msg.id, ATTACHMENT_ID);
                            assert.equal(msg.offset, 0);
                            const rawReq = /"req":(\d+)/.exec(data)?.[1];
                            const rawWatch = /"watch_req":(\d+)/.exec(data)?.[1];
                            assert.ok(rawReq && rawWatch, 'read_attachment carries req and watch_req');
                            assert.equal(rawWatch, attachmentWatchReq);
                            socket.send(`{"v":1,"type":"attachment_chunk","req":${rawReq},"session":${JSON.stringify(session)},"id":${JSON.stringify(ATTACHMENT_ID)},"offset":0,"data":${JSON.stringify(ATTACHMENT_BODY.toString('base64'))}}`);
                        } else if (msg.type === 'unwatch_attachments') {
                            assert.ok(scene.attachment, 'an unexpected attachment unwatch');
                            const rawReq = /"req":(\d+)/.exec(data)?.[1];
                            assert.equal(rawReq, attachmentWatchReq);
                        } else if (msg.type === 'file_start') {
                            assert.ok(scene.paste, 'an unexpected upload');
                            assert.equal(msg.session, session);
                            // op is a u64: past 2^53 a JSON number rounds, so
                            // the mock echoes the raw digits, never the parsed value.
                            const rawOp = /"op":(\d+)/.exec(data)?.[1];
                            assert.ok(rawOp, 'file_start carries an op');
                            upload = { op: rawOp, name: msg.name, size: msg.size, text: msg.text };
                            socket.send(`{"v":1,"type":"file_progress","op":${rawOp},"next_offset":0}`);
                        } else if (msg.type === 'file_chunk') {
                            assert.equal(/"op":(\d+)/.exec(data)?.[1], upload?.op);
                            assert.equal(msg.offset, 0);
                            upload.chunk = msg.data;
                            socket.send(`{"v":1,"type":"action_ack","op":${upload.op},"outcome":"accepted"}`);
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
            const composer = mirror.getByRole('textbox', { name: 'Сообщение в сессию', exact: true });
            const selectSession = () => click(mirror.getByRole('treeitem', { name: scene.title, exact: true }));
            const waitSession = async ({ waitLive = true } = {}) => {
                // The paste scene's caps mount the composer instead of the read-only line.
                if (scene.paste) await composer.waitFor();
                else await footer.waitFor();
                await mirror.getByText(scene.request, { exact: true }).waitFor();
                if (waitLive) await live.waitFor();
            };
            const shot = (suffix = '') => capture(page, resolve(shots, `${run.name}-${scene.name}${suffix}.png`), scene,
                run.name === 'cpu' ? 'canvas[data-rune-cpu]' : 'canvas[data-rune-canvas]');
            if (scene.unread) {
                const button = name => mirror.getByRole('button', { name, exact: true });
                await click(button('Доставка Telegram'));
                await mirror.getByText('Личный чат · пауза истекла, ждём отправки', {exact: true}).waitFor();
                await click(button('Доставка Telegram'));
                await click(button('Хабы · Непрочитанные: 9'));
                await button('Birch · Непрочитанные: 4').waitFor();
                await shot('-hubs');
                await click(button('Atlas · Непрочитанные: 5'));
                await button('Atlas: 2 · Непрочитанные: 5').waitFor();
                assert.deepEqual(frames, attachedFrames, 'hub navigation must not fetch transcripts');
                // Controlled browser events, NOT a real tab switch: Chromium
                // headless can leave every page in the foreground. Verify the
                // native state before the override and after restoring it.
                const active = () => page.evaluate(() => [document.hidden, document.hasFocus()]);
                assert.deepEqual(await active(), [false, true]);
                await page.evaluate(() => {
                    Object.defineProperty(document, 'hasFocus', {configurable: true, value: () => false});
                    window.dispatchEvent(new Event('blur'));
                });
                assert.deepEqual(await active(), [false, false]);
                await click(mirror.getByRole('treeitem', {name: `${scene.title} · Непрочитанные: 2`, exact: true}));
                await live.waitFor();
                await mirror.getByText('Новые сообщения', {exact: true}).waitFor();
                await shot('-unfocused');
                assert.deepEqual(frames, sessionFrames);
                await page.evaluate(() => {
                    Object.defineProperty(document, 'hidden', {configurable: true, value: true});
                    delete document.hasFocus;
                    window.dispatchEvent(new Event('focus'));
                });
                assert.deepEqual(await active(), [true, true]);
                await shot('-hidden');
                assert.deepEqual(frames, sessionFrames);
                allowViewed = true;
                await page.evaluate(() => {
                    document.dispatchEvent(new Event('visibilitychange'));
                    delete document.hidden;
                    document.dispatchEvent(new Event('visibilitychange'));
                });
                assert.deepEqual(await active(), [false, true]);
                // Rune moves the focused field out of the accessibility mirror.
                const composerFocused = () => {
                    const el = document.activeElement;
                    return el instanceof HTMLTextAreaElement && el.getAttribute('aria-label') === 'Сообщение в сессию';
                };
                const focusComposer = async () => {
                    if (!await page.evaluate(composerFocused)) await click(composer);
                    await page.waitForFunction(composerFocused);
                };
                await focusComposer();
                await button('Хабы · Непрочитанные: 7').waitFor();
                await click(button('Доставка Telegram'));
                await mirror.getByText('Личный чат · доставка восстановлена', {exact: true}).waitFor();
                await click(button('Доставка Telegram'));
                await focusComposer();
                await page.keyboard.insertText(rejected);
                await page.keyboard.press('Enter');
                await button('Изменить').waitFor();
                await focusComposer();
                await page.keyboard.insertText('другой запрос');
                await page.keyboard.press('Enter');
                await mirror.getByText('Новый ответ', {exact: true}).waitFor();
                assert.equal(await mirror.getByText(/\/sample/).count(), 0);
                await shot('-refused');
                await click(button('Изменить'));
                await page.waitForFunction(value => document.activeElement?.value === value, rejected);
                assert.equal(submitted, 2);
            } else if (scene.slot) {
                await selectSession();
                await waitSession();
                if (scene.attachment) {
                    await mirror.getByText('report.md', { exact: true }).waitFor();
                    await mirror.getByText(/Telegram: подтверждено/).waitFor();
                    await mirror.getByText(/synthetic <img src=x/).waitFor();
                    await click(mirror.getByRole('button', { name: 'Скачать', exact: true }));
                    await mirror.getByRole('button', { name: 'Сохранить', exact: true }).waitFor();
                    assert.equal(await page.locator('img[src="x"]').count(), 0);
                    assert.equal(await page.evaluate(() => window.__xss), false);
                    const downloadPromise = page.waitForEvent('download');
                    await click(mirror.getByRole('button', { name: 'Сохранить', exact: true }));
                    const download = await downloadPromise;
                    assert.equal(download.suggestedFilename(), 'report.md');
                    const saved = await readFile(await download.path());
                    assert.deepEqual(saved, ATTACHMENT_BODY);
                    assert.equal(createHash('sha256').update(saved).digest('hex'), ATTACHMENT_SHA);
                    assert.equal(mainNavigations, 1, 'no navigation on save');
                    assert.equal(page.url(), `${base}/?cpu=${run.cpu}`);
                    await mirror.getByText('Передано браузеру.', { exact: true }).waitFor();
                    const urls = await page.evaluate(() => window.__objectUrls);
                    assert.equal(urls.created.length, 1, 'one temporary Blob URL');
                    assert.equal(urls.created[0].size, ATTACHMENT_BODY.length);
                    assert.equal(urls.created[0].type, 'application/octet-stream');
                    await page.waitForFunction(() => window.__objectUrls.revoked.length >= 1,
                        null, { timeout: 10000 });
                    const revoked = await page.evaluate(() => window.__objectUrls);
                    assert.ok(revoked.revoked.includes(revoked.created[0].url),
                        'the object URL is revoked after the browser took the Blob');
                    assert.equal(await page.locator('a[download]').count(), 0);
                    await shot();
                }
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
                if (scene.paste) {
                    // Synthetic ClipboardEvents prove the paste-handler integration
                    // (bridge → rune → the composer's hook), not OS clipboard coverage.
                    const pngBytes = Buffer.from(PASTE_PNG, 'base64');
                    const waitFrames = async n => {
                        for (let i = 0; i < 200 && frames.length < n; i++) await new Promise(r => setTimeout(r, 50));
                        assert.equal(frames.length, n, 'the expected wire frames arrived');
                    };
                    await click(composer);
                    // Review A1: a clipboard read that resolves only after a
                    // root switch must not attach to the new root. The paste's
                    // captured target path is scoped to the starting root (the
                    // composer block's key carries the root), so rune drops the
                    // deferred paste once another root's composer has focus.
                    await page.evaluate(bytes => {
                        const original = File.prototype.arrayBuffer;
                        window.__pasteGate = new Promise(resolve => {
                            window.__releasePaste = () => {
                                File.prototype.arrayBuffer = original;
                                resolve();
                            };
                        });
                        File.prototype.arrayBuffer = function () {
                            return this.name === 'gated.png'
                                ? window.__pasteGate.then(() => original.call(this))
                                : original.call(this);
                        };
                        const dt = new DataTransfer();
                        dt.items.add(new File([new Uint8Array(bytes)], 'gated.png', { type: 'image/png' }));
                        document.activeElement.dispatchEvent(
                            new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
                    }, [...pngBytes]);
                    // Switch to another live root and focus its composer while
                    // the read is still gated.
                    const switched = frames.length + 2;
                    await click(mirror.getByRole('treeitem', { name: '[atlas] notebook · Навигация в заметках', exact: true }));
                    await waitFrames(switched);
                    await click(composer);
                    await page.evaluate(() => window.__releasePaste());
                    // A leaked stage may land a beat after the release; give
                    // it a window before declaring the paste dropped.
                    const leaked = await mirror.getByText(/^📎 clipboard-\d{8}-\d{6}\.png$/)
                        .waitFor({ timeout: 3000 }).then(() => true, () => false);
                    assert.ok(!leaked, 'a paste started in another root must not stage here');
                    // Back to the scene's own root for the real paste flow; the
                    // feed is still watched, so the switch sends no frames — the
                    // saved UI slot is the deterministic signal it happened.
                    await selectSession();
                    await page.waitForFunction(key => JSON.parse(localStorage.getItem(key))?.view_v2?.slot === 2, uiPrefs);
                    await waitSession();
                    await click(composer);
                    await page.keyboard.insertText('подпись из браузера');
                    await page.evaluate(bytes => {
                        const dt = new DataTransfer();
                        dt.items.add(new File([new Uint8Array(bytes)], 'screenshot.png', { type: 'image/png' }));
                        document.activeElement.dispatchEvent(
                            new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
                    }, [...pngBytes]);
                    await mirror.getByText(/^📎 clipboard-\d{8}-\d{6}\.png$/).waitFor();
                    await click(mirror.getByRole('button', { name: 'Отправить', exact: true }));
                    for (let i = 0; i < 200 && !upload?.chunk; i++) await new Promise(r => setTimeout(r, 50));
                    assert.ok(upload?.chunk, 'the upload finished');
                    assert.match(upload.name, /^clipboard-\d{8}-\d{6}\.png$/);
                    assert.equal(upload.size, pngBytes.length);
                    assert.equal(upload.text, 'подпись из браузера');
                    assert.deepEqual(Buffer.from(upload.chunk, 'base64'), pngBytes);
                    await mirror.getByText('Отправлено агенту…', { exact: true }).waitFor();
                    // A text-only synthetic paste is the plain paste.
                    await click(composer);
                    await page.evaluate(() => {
                        const dt = new DataTransfer();
                        dt.setData('text/plain', 'только текст');
                        document.activeElement.dispatchEvent(
                            new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }));
                    });
                    await page.waitForFunction(() => document.activeElement?.value === 'только текст');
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
