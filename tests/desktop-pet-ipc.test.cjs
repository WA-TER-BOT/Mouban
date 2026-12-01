const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

// Execute the production request and state-machine functions, with native IPC
// and the clock replaced. No Tauri process or personal configuration is used.
const source = fs.readFileSync(path.join(__dirname, '../src/desktop-pet.js'), 'utf8');
function section(start, end) {
  const from = source.indexOf(start);
  const to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, `Missing production section: ${start}`);
  return source.slice(from, to);
}

function harness(nativeInvoke) {
  let now = 0;
  let nextId = 0;
  const timers = new Map();
  const calls = [];
  const context = vm.createContext({
    window: { __TAURI__: { core: { invoke: nativeInvoke } } },
    console: { warn() {} },
    performance: { now: () => now },
    setTimeout: (fn, delay) => { const id = ++nextId; timers.set(id, { fn, at: now + delay }); return id; },
    clearTimeout: id => timers.delete(id),
    motion: { endDrag: () => calls.push('end') },
    setPose: pose => calls.push(pose || 'idle'),
    say: () => calls.push('failure'),
    updateDragPose() {},
    hitRegions: () => [],
  });
  vm.runInContext(`
    let dragSession, dragStart, suppressClickUntil = 0, actionTimer, pendingAction;
    let captionText = '', captionMuted = false, captionRevision = 0, captionSending = false;
    let hitRevision = 0, hitUpdating = false;
    ${section('function invoke(', 'const listen =')}
    ${section('function sendCaption()', 'function say(')}
    ${section('function updateHitRegions()', 'function sizeSprite(')}
    ${section('function endDrag(', 'function beginDrag(')}
  `, context);
  const flush = async () => { for (let i = 0; i < 16; i += 1) await Promise.resolve(); };
  const advance = async duration => {
    const until = now + duration;
    await flush();
    for (;;) {
      const next = [...timers].filter(([, timer]) => timer.at <= until).sort((a, b) => a[1].at - b[1].at)[0];
      if (!next) break;
      const [id, timer] = next;
      now = timer.at;
      timers.delete(id);
      timer.fn();
      await flush();
    }
    now = until;
    await flush();
  };
  return { run: code => vm.runInContext(code, context), advance, flush, calls, timers };
}

test('a stuck pointer request releases the drag and its interaction guard', async () => {
  const h = harness(() => new Promise(() => {}));
  h.run('dragSession = {}; void pollDrag(dragSession);');
  await h.advance(2499);
  assert.equal(h.run('dragSession !== null'), true);
  await h.advance(1);
  assert.equal(h.run('dragSession'), null);
  assert.deepEqual(h.calls, ['end', 'failure']);
  assert.equal(h.timers.size, 0);
});

test('a late old reply cannot end or change a newer drag', async () => {
  let oldReply;
  const h = harness(() => new Promise(resolve => { oldReply = resolve; }));
  h.run('dragSession = {}; void pollDrag(dragSession);');
  await h.advance(2500);
  h.run('dragSession = { newest: true };');
  oldReply({ pressed: false, in_move_size: false, x: 0, y: 0 });
  await h.flush();
  assert.equal(h.run('dragSession.newest'), true);
  assert.deepEqual(h.calls, ['end', 'failure']);
});

test('a healthy long drag renews every request and lands normally on release', async () => {
  let pressed = true;
  let samples = 0;
  const h = harness(() => Promise.resolve({ pressed, in_move_size: pressed, x: ++samples, y: 0 }));
  h.run('dragSession = { initialDx: 0, initialDy: 0 }; void pollDrag(dragSession);');
  await h.advance(12000);
  assert.ok(samples > 100);
  assert.equal(h.run('dragSession !== null'), true);
  assert.equal(h.calls.length, 0);
  pressed = false;
  await h.advance(80);
  assert.equal(h.run('dragSession'), null);
  assert.deepEqual(h.calls, ['end', 'landing']);
});

test('stalled caption and hit-region replies release their single-flight flags', async () => {
  const h = harness(() => new Promise(() => {}));
  h.run("captionText = 'old'; sendCaption(); updateHitRegions();");
  assert.equal(h.run('captionSending && hitUpdating'), true);
  await h.advance(2500);
  assert.equal(h.run('captionSending || hitUpdating'), false);
  assert.equal(h.timers.size, 0);
});

test('successful caption and hit-region updates clear timeout timers', async () => {
  const h = harness(() => Promise.resolve());
  h.run("captionText = 'current'; sendCaption(); updateHitRegions();");
  await h.flush();
  assert.equal(h.run('captionSending || hitUpdating'), false);
  assert.equal(h.timers.size, 0);
});
