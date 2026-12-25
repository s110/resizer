/**
 * Browser tests for the parts of the interface that only exist in the page:
 * the ffmpeg setup screen, the enlarged previews, the A/B overlay
 * comparison, the convert / clear / open-output / quit buttons, dropping files,
 * retrying a batch that failed, keyboard focus, narrow windows, and originals
 * the browser cannot show. Run by CI (see .github/workflows/ci.yml):
 *
 *   node tests/ui/ui-test.mjs <path-to-resizer-binary>
 *
 * Requires ffmpeg on PATH and playwright-core with a Chromium available.
 */

import { chromium } from 'playwright-core';
import { spawn, execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import net from 'node:net';

const BIN = process.argv[2];
if (!BIN) {
  console.error('usage: node ui-test.mjs <path-to-resizer>');
  process.exit(2);
}

let failures = 0;
function check(name, cond, detail = '') {
  if (cond) {
    console.log(`  ok   ${name}`);
  } else {
    failures++;
    console.log(`  FAIL ${name}${detail ? ' — ' + detail : ''}`);
  }
}

function freePort() {
  return new Promise((resolve) => {
    const srv = net.createServer();
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

async function waitForServer(port, timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/api/state`);
      if (r.ok) return true;
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`server on ${port} never came up`);
}

async function startServer({ withFfmpeg, env: extra }) {
  const port = await freePort();
  const home = mkdtempSync(join(tmpdir(), 'resizer-ui-'));
  const temp = join(home, 'temp');
  mkdirSync(temp);
  const env = { ...process.env, HOME: home, XDG_DATA_HOME: home, LOCALAPPDATA: home, TMPDIR: temp, ...extra };
  if (!withFfmpeg) {
    // No ffmpeg anywhere, but a package manager on PATH (a stub that only
    // answers --version), so the screen has a real choice to offer.
    const fakeBin = join(home, 'fake-bin');
    execFileSync('mkdir', ['-p', fakeBin]);
    for (const pm of ['brew', 'apt-get']) {
      writeFileSync(join(fakeBin, pm), '#!/bin/sh\nexit 0\n');
      chmodSync(join(fakeBin, pm), 0o755);
    }
    env.PATH = fakeBin;
    env.FFMPEG_PATH = '/definitely/not/here';
  }
  const child = spawn(BIN, ['--port', String(port), '--no-browser'], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  child.stdout.resume();
  child.stderr.resume();
  await waitForServer(port);
  return { child, port, home, temp };
}

/** What the running server keeps in its temp folder. */
const scratchFiles = (srv) => readdirSync(srv.temp).flatMap((d) => readdirSync(join(srv.temp, d)));

function makeMedia() {
  const dir = mkdtempSync(join(tmpdir(), 'resizer-uimedia-'));
  execFileSync('ffmpeg', [
    '-y', '-v', 'error',
    '-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=30:duration=3',
    '-c:v', 'libx264', '-pix_fmt', 'yuv420p', join(dir, 'clip.mp4'),
  ]);
  return dir;
}

/* ---------------- test 1: ffmpeg setup screen ---------------- */
async function testSetupScreen(browser) {
  console.log('setup screen (ffmpeg missing)');
  const srv = await startServer({ withFfmpeg: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    await page.waitForSelector('#setup.open', { timeout: 10000 });

    check('setup screen is shown', await page.isVisible('#setup.open'));
    await page.waitForSelector('.method', { timeout: 10000 });
    const methods = await page.$$('.method');
    check('install methods are listed', methods.length >= 1, `found ${methods.length}`);

    check('a package manager is offered next to the download', methods.length >= 2,
      `found ${methods.length}`);

    const recommended = await page.$$('.method .badge:not(.warn)');
    check('exactly one method is marked recommended', recommended.length === 1,
      `found ${recommended.length}`);

    const selected = await page.$$('.method.on');
    check('a method is preselected', selected.length === 1, `${selected.length} selected`);

    // The user must be able to pick a different one before installing.
    const before = await page.getAttribute('.method.on', 'data-method');
    await methods[methods.length - 1].click();
    const nowSelected = await page.$$('.method.on');
    const after = await page.getAttribute('.method.on', 'data-method');
    check('choosing another method updates the selection',
      nowSelected.length === 1 && after !== before, `${before} -> ${after}`);

    const detail = await page.textContent('.method .why');
    check('the method explains what it will do', (detail || '').length > 20);

    check('install button is present', await page.isVisible('#doinstall'));
    // Nothing must have been installed just by opening the screen.
    const state = await (await fetch(`http://127.0.0.1:${srv.port}/api/state`)).json();
    check('nothing installs without the user asking', state.setup.installing === false);
  } finally {
    await page.close();
    srv.child.kill();
    rmSync(srv.home, { recursive: true, force: true });
  }
}

/* ---------------- test 2: previews + A/B overlay ---------------- */
async function testPreviewAndAB(browser) {
  console.log('preview size and A/B comparison');
  const srv = await startServer({ withFfmpeg: true });
  const mediaDir = makeMedia();
  const page = await browser.newPage({ viewport: { width: 1400, height: 1000 } });
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    check('setup screen stays hidden when ffmpeg works', !(await page.isVisible('#setup.open')));

    await page.fill('#folderpath', mediaDir);
    await page.click('#addfolder');
    await page.waitForSelector('[data-prev]', { timeout: 20000 });

    await page.click('[data-prev]');
    await page.waitForSelector('#modal.open', { timeout: 90000 });

    // A/B is the default and puts both clips in the same box.
    check('A/B overlay is the default mode', await page.isVisible('#abbox'));
    check('side-by-side is hidden in A/B mode', !(await page.isVisible('#sidewrap')));
    const layers = await page.$$('#abbox .layer video');
    check('both versions render in the same box', layers.length === 2, `found ${layers.length}`);
    // Only one comparison is on screen at a time — no duplicated players.
    const visiblePlayers = await page.$$eval('#modal video', (vs) =>
      vs.filter((v) => v.getBoundingClientRect().height > 0).length);
    check('exactly one pair of players is visible', visiblePlayers === 2,
      `${visiblePlayers} visible`);

    // The preview must be big enough to actually judge quality.
    const box = await page.locator('#abbox').boundingBox();
    check('preview is large', box && box.height >= 400, box ? `${Math.round(box.width)}x${Math.round(box.height)}` : 'no box');

    // Dragging the handle moves the split.
    const before = await page.getAttribute('#abbox', 'data-split');
    await page.mouse.move(box.x + box.width * 0.5, box.y + box.height / 2);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.2, box.y + box.height / 2, { steps: 8 });
    await page.mouse.up();
    const after = await page.getAttribute('#abbox', 'data-split');
    check('dragging moves the divider', parseFloat(after) < parseFloat(before) - 5,
      `${before} -> ${after}`);

    // Keyboard works too (accessibility).
    await page.locator('#abbox').focus();
    const beforeKey = parseFloat(await page.getAttribute('#abbox', 'data-split'));
    await page.keyboard.press('ArrowRight');
    const afterKey = parseFloat(await page.getAttribute('#abbox', 'data-split'));
    check('arrow keys move the divider', afterKey > beforeKey, `${beforeKey} -> ${afterKey}`);

    // Both halves must frame the same pixels, or the split compares framing
    // instead of quality.
    const fits = await page.$$eval('#abbox .layer video, #abbox .layer img', (els) =>
      els.map((e) => getComputedStyle(e).objectFit));
    check('both A/B layers share the same framing', fits.length === 2 && fits.every((f) => f === 'cover'),
      fits.join(', '));

    // The clip-path actually follows the split, i.e. the overlay really clips.
    const clip = await page.evaluate(() =>
      getComputedStyle(document.querySelector('#abbox .layer.after')).clipPath);
    check('the "after" layer is clipped to the split', /inset\(/.test(clip), clip);

    // Side-by-side mode still available.
    await page.click('#modeside');
    check('side-by-side mode shows two figures', await page.isVisible('#sidewrap'));
    check('A/B is hidden in side-by-side mode', !(await page.isVisible('#abbox')));
    const sideBox = await page.locator('#sidewrap video').first().boundingBox();
    check('side-by-side previews are large', sideBox && sideBox.width >= 350,
      sideBox ? `${Math.round(sideBox.width)}px wide` : 'no box');

    await page.click('#modeab');
    check('switching back to A/B works', await page.isVisible('#abbox'));

    // Closing stops playback (no orphaned decoders).
    await page.click('#closemodal');
    const leftovers = await page.$$('#abbox video');
    check('closing clears the players', leftovers.length === 0);

    // Esc while the preview is still generating cancels it: the late answer
    // must not reopen the modal. The route holds the real answer until
    // after Esc, so the order never depends on how fast ffmpeg is.
    let release;
    const held = new Promise((r) => { release = r; });
    let answered;
    const lateAnswer = new Promise((r) => { answered = r; });
    await page.route('**/api/preview', async (route) => {
      const response = await route.fetch();
      await held;
      await route.fulfill({ response });
      answered();
    });
    const asked = page.waitForRequest('**/api/preview');
    await page.click('[data-prev]');
    await asked;
    await page.keyboard.press('Escape');
    release();
    await lateAnswer;
    await page.waitForTimeout(300);
    check('Esc during generation keeps the modal closed', !(await page.isVisible('#modal.open')));
    await page.unroute('**/api/preview');

    await page.click('[data-prev]');
    const reopened = await page.waitForSelector('#modal.open', { timeout: 90000 })
      .then(() => true, () => false);
    check('the next preview still opens', reopened);

    // The keyboard stays in the dialog and goes back to where it came from.
    const reached = [];
    for (let i = 0; i < 8; i++) {
      await page.keyboard.press('Tab');
      reached.push(await page.evaluate(() => {
        const el = document.activeElement;
        return el === document.body || el.closest('#modal') ? '' : el.id || el.className;
      }));
    }
    check('Tab never reaches the page behind the preview', reached.every((r) => !r), reached.join(' '));
    await page.keyboard.press('Escape');
    const onOpener = () => page.evaluate(() => document.activeElement.matches('[data-prev]'));
    check('closing gives the focus back to its "previa" button', await onOpener());
    // The page asks for the state every 4 s and redraws the list.
    await page.waitForResponse('**/api/state', { timeout: 10000 });
    await page.waitForTimeout(200);
    check('the focus survives the next refresh of the list', await onOpener());
  } finally {
    await page.close();
    srv.child.kill();
    rmSync(srv.home, { recursive: true, force: true });
    rmSync(mediaDir, { recursive: true, force: true });
  }
}

/* ---------------- test 3: the action buttons ---------------- */
// "Convertir todo", "Vaciar lista" and "abrir" reach POST-only routes. A page
// that sends them as GET gets 404 and nothing converts, so drive the buttons
// and judge by the files that land in the output folder.
async function testConvertButtons(browser) {
  console.log('convert, clear and open-output buttons');
  const srv = await startServer({ withFfmpeg: true });
  const mediaDir = makeMedia();
  // A portrait photo next to the landscape clip: one batch, both kinds.
  execFileSync('ffmpeg', [
    '-y', '-v', 'error',
    '-f', 'lavfi', '-i', 'testsrc2=size=900x1600:rate=1:duration=1',
    '-frames:v', '1', join(mediaDir, 'photo.jpg'),
  ]);
  const outDir = join(srv.home, 'salida');
  const page = await browser.newPage({ viewport: { width: 1400, height: 1000 } });
  const toasts = [];
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    await page.exposeFunction('__toast', (t) => toasts.push(t));
    await page.evaluate(() => new MutationObserver(() => {
      const t = document.querySelector('#toast');
      if (t.style.display === 'block') window.__toast(t.textContent);
    }).observe(document.querySelector('#toast'), { attributes: true, childList: true }));

    await page.fill('#folderpath', mediaDir);
    await page.click('#addfolder');
    await page.waitForFunction(() => document.querySelectorAll('#queue .row').length === 2,
      null, { timeout: 20000 });
    check('the convert button is enabled with files ready', await page.isEnabled('#convert'));

    // Emptied to paste another folder, which takes the user some seconds: the
    // page asks for the state meanwhile and must not write the old one back.
    await page.fill('#outdir', '');
    for (let i = 0; i < 2; i++) await page.waitForResponse('**/api/state', { timeout: 10000 });
    await page.waitForTimeout(200);
    await page.keyboard.insertText(outDir);
    check('the output folder is not refilled while it is being edited',
      await page.inputValue('#outdir') === outDir, await page.inputValue('#outdir'));
    await page.click('#convert');
    const reached = await page.waitForFunction(
      () => document.querySelectorAll('#queue .chip.done').length === 2,
      null, { timeout: 120000 }).then(() => true, () => false);
    const chips = await page.$$eval('#queue .chip', (cs) => cs.map((c) => c.textContent).join(', '));
    check('every entry reaches "hecho" after "Convertir todo"', reached, chips);

    const state = await (await fetch(`http://127.0.0.1:${srv.port}/api/state`)).json();
    const outs = state.entries.map((e) => e.out_path || '');
    const names = outs.map((p) => p.split(/[\\/]/).pop()).sort();
    check('outputs land in the folder typed in the panel',
      outs.length === 2 && outs.every((p) => p.startsWith(outDir)), outs.join(', '));
    check('outputs carry the planned names',
      names.join(',') === 'clip-web.mp4,photo-web.jpg', names.join(','));
    const sizes = outs.map((p) => { try { return statSync(p).size; } catch { return 0; } });
    check('both output files are on disk and not empty', sizes.every((n) => n > 0), sizes.join(', '));
    check('the batch is over once both are done', state.converting === false);
    check('the convert button is disabled with nothing left', !(await page.isEnabled('#convert')));

    // "abrir" would launch the system file manager: answer it here, and
    // only check what the page sends.
    let openReq = null;
    let folderThen = '';
    await page.route('**/api/open-output', async (route) => {
      openReq = route.request();
      folderThen = (await (await fetch(`http://127.0.0.1:${srv.port}/api/state`)).json()).out_dir;
      route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' });
    });
    const typed = join(srv.home, 'recien-escrita');
    await page.fill('#outdir', typed);
    await page.click('#openout');
    await page.waitForTimeout(300);
    check('"abrir" sends a POST with the page token',
      openReq && openReq.method() === 'POST' && !!openReq.headers()['x-resizer-token'],
      openReq ? openReq.method() : 'no request');
    check('"abrir" opens the folder typed a moment ago', folderThen === typed, folderThen);

    await page.click('#clear');
    const emptied = await page.waitForFunction(
      () => document.querySelectorAll('#queue .row').length === 0,
      null, { timeout: 10000 }).then(() => true, () => false);
    const after = await (await fetch(`http://127.0.0.1:${srv.port}/api/state`)).json();
    check('"Vaciar lista" empties the list', emptied && after.entries.length === 0,
      `${after.entries.length} entries left`);
    check('the converted files survive "Vaciar lista"',
      outs.every((p) => existsSync(p)));

    // Adding a folder skips files already in the list. After a real clear
    // the same files come back as new entries, ready to convert again.
    const oldIds = state.entries.map((e) => e.id);
    await page.click('#addfolder');
    const back = await page.waitForFunction(
      () => [...document.querySelectorAll('#queue .chip')].filter((c) => c.textContent === 'listo').length === 2,
      null, { timeout: 20000 }).then(() => true, () => false);
    const again = await (await fetch(`http://127.0.0.1:${srv.port}/api/state`)).json();
    check('the same folder can be added again after clearing',
      back && again.entries.length === 2 && again.entries.every((e) => !oldIds.includes(e.id)),
      `ids ${oldIds.join(',')} -> ${again.entries.map((e) => e.id).join(',')}`);
    check('no action ended in an error toast',
      toasts.every((t) => !/not found|error/i.test(t)), toasts.join(' | '));
  } finally {
    await page.close();
    srv.child.kill();
    rmSync(srv.home, { recursive: true, force: true });
    rmSync(mediaDir, { recursive: true, force: true });
  }
}

/* ---------------- test 4: dropping files, and retrying ---------------- */
// Two loose files plus a folder dropped together, through the browser's own
// drag machinery: a synthetic DragEvent would keep its data alive for as long
// as the page likes, and hide a handler that reads it too late.
async function testDropAndRetry(browser) {
  console.log('dropping several files and retrying a failed batch');
  const srv = await startServer({ withFfmpeg: true });
  const mediaDir = makeMedia();
  const photo = join(mediaDir, 'photo.jpg');
  execFileSync('ffmpeg', [
    '-y', '-v', 'error',
    '-f', 'lavfi', '-i', 'testsrc2=size=900x1600:rate=1:duration=1', '-frames:v', '1', photo,
  ]);
  const session = join(mediaDir, 'sesion');
  mkdirSync(session);
  copyFileSync(photo, join(session, 'retrato.jpg'));
  copyFileSync(photo, join(session, 'detalle.jpg'));
  const page = await browser.newPage({ viewport: { width: 1400, height: 1000 } });
  const names = () => page.$$eval('#queue .name', (ns) => ns.map((n) => n.textContent).sort().join(','));
  const chips = (cls) => page.locator(`#queue .chip.${cls}`).count();
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    const box = await page.locator('#drop').boundingBox();
    const cdp = await page.context().newCDPSession(page);
    const dropAt = async (x, y, files) => {
      const data = { items: [], files, dragOperationsMask: 1 };
      for (const type of ['dragEnter', 'dragOver', 'drop']) {
        await cdp.send('Input.dispatchDragEvent', { type, x, y, data });
      }
    };
    await dropAt(box.x + box.width / 2, box.y + box.height / 2,
      [join(mediaDir, 'clip.mp4'), photo, session]);
    await page.waitForFunction(() => document.querySelectorAll('#queue .row').length === 4,
      null, { timeout: 20000 }).catch(() => {});
    check('every dropped file and folder reaches the list',
      await names() === 'clip.mp4,detalle.jpg,photo.jpg,retrato.jpg', await names());

    // Next to the box, over the settings: the page has to take those too. Both
    // files are broken, and one message has to name them both.
    const broken = ['rota-1.jpg', 'rota-2.jpg'].map((n) => join(mediaDir, n));
    for (const f of broken) writeFileSync(f, 'esto no es una foto');
    await dropAt(1300, 300, broken);
    const told = await page.waitForFunction(() =>
      /rota-1\.jpg/.test(document.querySelector('#toast')?.textContent)
      && /rota-2\.jpg/.test(document.querySelector('#toast').textContent),
    null, { timeout: 20000 }).then(() => true, () => false);
    const message = await page.textContent('#toast').catch(() => 'no toast');
    check('files dropped next to the box are taken, and the unreadable ones named', told,
      `${page.url()} ${message}`);
    check('the reason they share is given once', message.split('contenido dañado').length === 2, message);

    // Emptying the list would throw four uploads away: it asks first.
    let asked = '';
    page.once('dialog', (d) => { asked = d.message(); d.dismiss(); });
    await page.click('#clear');
    check('clearing uploads that were not converted asks first',
      /4 archivos/.test(asked) && await page.locator('#queue .row').count() === 4, asked);

    // An output folder that cannot exist (its parent is a file): all fail.
    await page.fill('#outdir', join(photo, 'salida'));
    await page.click('#openout');
    const refused = await page.waitForFunction(() =>
      /No pude crear la carpeta/.test(document.querySelector('#toast').textContent),
    null, { timeout: 10000 }).then(() => true, () => false);
    check('"abrir" says so when the folder cannot exist', refused, await page.textContent('#toast'));
    await page.click('#convert');
    await page.waitForFunction(() => document.querySelectorAll('#queue .chip.error').length === 4,
      null, { timeout: 30000 }).catch(() => {});
    check('an impossible output folder fails every entry', await chips('error') === 4);
    const copies = () => scratchFiles(srv).filter((n) => n.startsWith('in-')).length;
    check('a failed upload keeps its copy for the retry', copies() === 4, `${copies()} copies`);

    // Correcting the folder is enough: nothing has to be uploaded again.
    const outDir = join(srv.home, 'salida');
    await page.fill('#outdir', outDir);
    const canRetry = await page.isEnabled('#convert');
    check('a batch that failed can be retried', canRetry);
    if (canRetry) await page.click('#convert');
    await page.waitForFunction(() => document.querySelectorAll('#queue .chip.done').length === 4,
      null, { timeout: 60000 }).catch(() => {});
    check('the retry converts them all and clears the errors',
      await chips('done') === 4 && await page.locator('#queue .errline').count() === 0,
      `${await chips('done')} done`);
    check('the outputs are in the corrected folder',
      ['clip-web.mp4', 'photo-web.jpg', 'retrato-web.jpg', 'detalle-web.jpg']
        .every((n) => existsSync(join(outDir, n))));
    await page.waitForFunction(() => document.querySelector('#convert').textContent !== 'Convirtiendo…',
      null, { timeout: 10000 });
    check('the copies of the uploads go once they are converted', copies() === 0, scratchFiles(srv).join(', '));

    // The only way out of a program without a window. Nothing is left to lose,
    // so it does not ask.
    const ended = new Promise((r) => srv.child.once('exit', (code) => r(code)));
    await page.click('#quit');
    const code = await Promise.race([ended, new Promise((r) => setTimeout(r, 10000, 'still running'))]);
    check('"cerrar resizer" ends the program and its temp folder',
      code === 0 && readdirSync(srv.temp).length === 0, `${code}, ${readdirSync(srv.temp).join(', ')}`);
    const farewell = await page.waitForFunction(() =>
      /se cerró/.test(document.querySelector('#ffstatus').textContent)
      && /cerrar esta pestaña/.test(document.querySelector('#toast').textContent),
    null, { timeout: 5000 }).then(() => true, () => false);
    check('and the page says so', farewell, await page.textContent('#toast'));
  } finally {
    await page.close();
    srv.child.kill();
    rmSync(srv.home, { recursive: true, force: true });
    rmSync(mediaDir, { recursive: true, force: true });
  }
}

/* ---------------- test 5: a phone clip, a scan and a narrow window ---------------- */
// A clip recorded upright (stored on its side with a rotation flag) and a
// photo in a format no browser shows, in a window with little room.
async function testAwkwardMedia(browser) {
  console.log('rotated clip, unsupported original, narrow window, server gone');
  const srv = await startServer({ withFfmpeg: true });
  const mediaDir = makeMedia();
  const clip = join(mediaDir, 'clip.mp4');
  execFileSync('ffmpeg', ['-y', '-v', 'error', '-display_rotation', '90', '-i', clip,
    '-c', 'copy', join(mediaDir, 'telefono.mp4')]);
  execFileSync('ffmpeg', ['-y', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=900x1600:rate=1:duration=1',
    '-frames:v', '1', join(mediaDir, 'escaneo.tif')]);
  const page = await browser.newPage({ viewport: { width: 1000, height: 900 } });
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    await page.fill('#folderpath', mediaDir);
    await page.press('#folderpath', 'Enter');
    await page.waitForFunction(() => document.querySelectorAll('#queue .row').length === 3,
      null, { timeout: 20000 }).catch(() => {});
    const rows = await page.$$eval('#queue .row', (rs) => rs.map((r) =>
      r.querySelector('.name').textContent + ' ' + r.querySelector('.meta').textContent).join(' | '));
    check('Enter adds the folder, with sizes as the eye sees them',
      rows === 'clip.mp4 1280×720 · 3s | escaneo.tif 900×1600 · imagen | telefono.mp4 720×1280 · 3s', rows);

    for (const width of [375, 1000, 1280]) {
      await page.setViewportSize({ width, height: 900 });
      const fit = await page.evaluate(() => ({
        cut: [...document.querySelectorAll('.name')].some((n) => n.scrollWidth > n.clientWidth),
        overflow: document.documentElement.scrollWidth - innerWidth,
      }));
      check(`names are readable and nothing overflows at ${width}px`, !fit.cut && fit.overflow <= 0,
        JSON.stringify(fit));
    }

    await page.click('[data-prev][aria-label*="escaneo.tif"]');
    await page.waitForSelector('#modal.open', { timeout: 90000 });
    const said = await page.waitForSelector('#ablayerA .nomedia', { timeout: 5000 })
      .then((n) => n.textContent(), () => '');
    check('an original the browser cannot show is explained', /no puede mostrar/.test(said), said);
    check('its result is still shown', await page.evaluate(() =>
      document.querySelector('#ablayerB img')?.naturalWidth > 0));
    await page.keyboard.press('Escape');

    srv.child.kill();
    const told = await page.waitForFunction(() => /se cerró/.test(document.querySelector('#ffstatus').textContent),
      null, { timeout: 10000 }).then(() => true, () => false);
    check('the page says so when resizer is closed', told);
  } finally {
    await page.close();
    srv.child.kill();
    rmSync(srv.home, { recursive: true, force: true });
    rmSync(mediaDir, { recursive: true, force: true });
  }
}

/* ---------------- test 6: several previews at once ---------------- */
// Each preview takes three seconds here, on any machine: an ffmpeg that waits
// before writing one stands for a heavy clip.
async function testPreviewBurst(browser) {
  console.log('several previews at once');
  const bin = mkdtempSync(join(tmpdir(), 'resizer-uibin-'));
  writeFileSync(join(bin, 'ffmpeg'), '#!/bin/sh\ncase "$*" in *preview-*) sleep 3;; esac\nexec ffmpeg "$@"\n');
  writeFileSync(join(bin, 'ffprobe'), '#!/bin/sh\nexec ffprobe "$@"\n');
  for (const tool of ['ffmpeg', 'ffprobe']) chmodSync(join(bin, tool), 0o755);
  const srv = await startServer({ withFfmpeg: true, env: { FFMPEG_PATH: join(bin, 'ffmpeg') } });
  const mediaDir = makeMedia();
  for (const n of [2, 3, 4, 5]) copyFileSync(join(mediaDir, 'clip.mp4'), join(mediaDir, `clip${n}.mp4`));
  const page = await browser.newPage({ viewport: { width: 1400, height: 1000 } });
  try {
    await page.goto(`http://127.0.0.1:${srv.port}/`, { waitUntil: 'networkidle' });
    await page.fill('#folderpath', mediaDir);
    await page.click('#addfolder');
    await page.waitForFunction(() => document.querySelectorAll('#queue .row').length === 5,
      null, { timeout: 20000 });
    for (const button of await page.$$('[data-prev]')) await button.click();
    const asked = Date.now();
    await fetch(`http://127.0.0.1:${srv.port}/api/state`);
    check('the server still answers while previews are made', Date.now() - asked < 1500,
      `${Date.now() - asked} ms`);
    await page.waitForSelector('#modal.open', { timeout: 90000 });
    const title = await page.textContent('#prevtitle');
    check('the last preview asked for is the one shown', title.startsWith('clip5.mp4'), title);
    // The first was under way when the others came: those in between are skipped.
    const made = scratchFiles(srv).filter((n) => n.startsWith('preview-'));
    check('the ones nobody waits for are not made', made.length === 2, made.join(', '));
  } finally {
    await page.close();
    srv.child.kill();
    for (const dir of [srv.home, mediaDir, bin]) rmSync(dir, { recursive: true, force: true });
  }
}

const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM_PATH || undefined,
});
try {
  await testSetupScreen(browser);
  await testPreviewAndAB(browser);
  await testConvertButtons(browser);
  await testDropAndRetry(browser);
  await testAwkwardMedia(browser);
  await testPreviewBurst(browser);
} finally {
  await browser.close();
}

console.log(failures === 0 ? '\nall UI checks passed' : `\n${failures} UI check(s) failed`);
process.exit(failures === 0 ? 0 : 1);
