const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

// Run the whole production module with native APIs and time replaced. Removing
// its single export permits a VM context without changing its movement logic.
const source = fs.readFileSync(path.join(__dirname, '../src/desktop-pet-motion.js'), 'utf8');
assert.match(source, /^export function createPetMotion\(/m);
const executable = source.replace(/^export (?=function createPetMotion\()/m, '');

function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
}

function eventTarget(extra = {}) {
  const listeners = new Map();
  return Object.assign(extra, {
    addEventListener(name, listener) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(listener);
    },
    dispatch(name, event = {}) {
      for (const listener of listeners.get(name) || []) listener(event);
    },
  });
}

function harness(options = {}) {
  let now = 0;
  let nextTimer = 0;
  let position = { x: 500, y: 600, ...options.position };
  const size = options.size || { width: 220, height: 240 };
  const monitor = options.monitor || {
    scaleFactor: 1,
    workArea: { position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 } },
  };
  const timers = new Map();
  const moves = [];
  const rollStarts = [];
  const rollEnds = [];
  const nativeEvents = new Map();
  const preferences = new Map([['mouban.pet.roaming', 'false']]);
  const classes = new Set();
  let activeMoves = 0;
  let maxActiveMoves = 0;
  let visibilityChecks = 0;
  let closeRequested;
  const spirit = eventTarget({
    classList: {
      add: (...names) => names.forEach(name => classes.add(name)),
      remove: (...names) => names.forEach(name => classes.delete(name)),
      contains: name => classes.has(name),
      toggle(name, enabled = !classes.has(name)) {
        if (enabled) classes.add(name); else classes.delete(name);
        return enabled;
      },
    },
  });
  const document = eventTarget({ hidden: false });
  const petWindow = {
    async isVisible() {
      visibilityChecks += 1;
      return options.visibility ? options.visibility(visibilityChecks) : true;
    },
    async outerPosition() { return { ...position }; },
    async outerSize() { return { ...size }; },
    async setPosition(next) {
      const move = { x: next.x, y: next.y, at: now };
      moves.push(move);
      activeMoves += 1;
      maxActiveMoves = Math.max(maxActiveMoves, activeMoves);
      try {
        if (options.move) await options.move(move, moves.length - 1);
        position = { x: next.x, y: next.y };
      } finally { activeMoves -= 1; }
    },
    async onCloseRequested(listener) { closeRequested = listener; return () => {}; },
  };
  const window = eventTarget({
    __TAURI__: {
      window: {
        getCurrentWindow: () => petWindow,
        currentMonitor: async () => monitor,
        availableMonitors: async () => [monitor],
        PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
      },
      event: {
        async listen(name, listener) { nativeEvents.set(name, listener); return () => {}; },
      },
    },
  });
  const math = Object.create(Math);
  math.random = () => options.random ?? 0.25;
  const context = vm.createContext({
    window, document, Math: math,
    localStorage: {
      getItem: key => preferences.get(key) ?? null,
      setItem: (key, value) => preferences.set(key, value),
    },
    console: { warn() {} },
    performance: { now: () => now },
    setTimeout(fn, delay) {
      const id = ++nextTimer;
      timers.set(id, { fn, at: now + delay });
      return id;
    },
    clearTimeout: id => timers.delete(id),
  });
  vm.runInContext(executable, context, { filename: 'desktop-pet-motion.js' });
  const motion = context.createPetMotion({
    spirit,
    say() {},
    onRollStart(direction) { rollStarts.push({ direction, at: now }); classes.add('rolling'); },
    onRollEnd() { rollEnds.push(now); classes.delete('rolling'); },
  });
  const flush = async () => { for (let i = 0; i < 48; i += 1) await Promise.resolve(); };
  async function advance(duration) {
    const until = now + duration;
    await flush();
    let executed = 0;
    for (;;) {
      const next = [...timers].filter(([, timer]) => timer.at <= until)
        .sort((a, b) => a[1].at - b[1].at || a[0] - b[0])[0];
      if (!next) break;
      assert.ok(++executed < 10000, 'unexpected timer loop');
      const [id, timer] = next;
      now = timer.at;
      timers.delete(id);
      timer.fn();
      await flush();
    }
    now = until;
    await flush();
  }
  return {
    motion, spirit, document, window, moves, rollStarts, rollEnds, classes, timers,
    flush, advance, monitor, size,
    position: () => ({ ...position }),
    maxActiveMoves: () => maxActiveMoves,
    emit: (name, payload) => nativeEvents.get(name)({ payload }),
    close: () => closeRequested(),
    preferences,
  };
}

function assertInsideWorkArea(h) {
  const area = h.monitor.workArea;
  for (const move of h.moves) {
    assert.ok(move.x >= area.position.x && move.x + h.size.width <= area.position.x + area.size.width,
      `horizontal work area violated at ${move.x}`);
    assert.ok(move.y >= area.position.y && move.y + h.size.height <= area.position.y + area.size.height,
      `vertical work area violated at ${move.y}`);
  }
}

for (const [label, random, direction] of [['left', 0.25, -1], ['right', 0.75, 1]]) {
  test(`roll moves the actual window ${label} for approximately three sprite cycles`, async () => {
    const h = harness({ random });
    const rolled = h.motion.roll();
    await h.advance(3000);
    assert.equal(await rolled, true);
    assert.ok(h.moves.length > 2, 'roll must move through intermediate positions');
    assert.equal(h.position().x, 500 + direction * 110);
    assert.ok(h.moves.every(move => move.y === 600), 'roll must preserve its vertical position');
    assert.equal(h.rollStarts.length, 1);
    assert.equal(h.rollStarts[0].direction, direction);
    assert.equal(h.rollEnds.length, 1);
    const elapsed = h.moves.at(-1).at - h.rollStarts[0].at;
    assert.ok(elapsed >= 2600 && elapsed <= 2750, `unexpected roll duration: ${elapsed}`);
    assert.equal(h.classes.has('rolling'), false);
    assert.equal(h.preferences.get('mouban.pet.roaming'), 'false');
    assert.equal(h.maxActiveMoves(), 1);
    assertInsideWorkArea(h);
  });
}

test('negative-coordinate DPI monitor uses physical movement and turns away from its edge', async () => {
  const h = harness({
    random: 0.75,
    position: { x: -2030, y: 500 },
    size: { width: 330, height: 360 },
    monitor: { scaleFactor: 1.5, workArea: {
      position: { x: -2560, y: 100 }, size: { width: 900, height: 1400 },
    } },
  });
  const rolled = h.motion.roll();
  await h.advance(3000);
  assert.equal(await rolled, true);
  assert.equal(h.rollStarts[0].direction, -1);
  assert.equal(h.position().x, -2195);
  assert.ok(h.moves.every(move => move.y === 500));
  assertInsideWorkArea(h);
});

test('left edge turns inward, and narrow work areas clamp the whole window', async () => {
  const h = harness({
    random: 0.25,
    position: { x: 5, y: 10 },
    monitor: { scaleFactor: 1, workArea: {
      position: { x: 0, y: 0 }, size: { width: 280, height: 300 },
    } },
  });
  const rolled = h.motion.roll();
  await h.advance(3000);
  assert.equal(await rolled, true);
  assert.equal(h.rollStarts[0].direction, 1);
  assert.equal(h.position().x, 60);
  assert.ok(h.moves.every(move => move.y === 10));
  assertInsideWorkArea(h);
});

test('pointer hover preserves a manual roll, while a new action stops it', async () => {
  const h = harness();
  const rolled = h.motion.roll();
  await h.advance(300);
  const beforeHover = h.moves.length;
  h.spirit.dispatch('pointerenter');
  await h.advance(300);
  assert.ok(h.moves.length > beforeHover);
  h.document.dispatch('pointerdown');
  const canceledAt = h.moves.length;
  await h.advance(3000);
  assert.equal(await rolled, false);
  assert.equal(h.moves.length, canceledAt);
  assert.equal(h.rollEnds.length, 1);
});

for (const [label, cancel] of [
  ['stop/menu', h => h.motion.stop()],
  ['drag', h => { h.motion.beginDrag(); h.classes.add('carried'); }],
  ['document hidden', h => { h.document.hidden = true; h.document.dispatch('visibilitychange'); }],
  ['native hidden', h => h.emit('desktop-pet-changed', { enabled: true, visible: false })],
  ['close', h => h.close()],
  ['keydown', h => h.document.dispatch('keydown')],
]) {
  test(`${label} cancels a roll without issuing another native move`, async () => {
    const h = harness();
    const rolled = h.motion.roll();
    await h.advance(500);
    assert.ok(h.moves.length > 1);
    cancel(h);
    const count = h.moves.length;
    await h.advance(3000);
    assert.equal(await rolled, false);
    assert.equal(h.moves.length, count);
    assert.equal(h.rollEnds.length, 1);
    assert.equal(h.classes.has('rolling'), false);
    if (label === 'drag') assert.equal(h.classes.has('carried'), true);
  });
}

test('late visibility reply after cancellation cannot start a native move', async () => {
  const gate = deferred();
  const h = harness({ visibility: () => gate.promise });
  const rolled = h.motion.roll();
  await h.flush();
  h.motion.stop();
  gate.resolve(true);
  await h.flush();
  assert.equal(await rolled, false);
  assert.equal(h.moves.length, 0);
  assert.equal(h.rollStarts.length, 0);
});

test('a canceled in-flight move may finish but cannot reposition again or end a new drag pose', async () => {
  const gate = deferred();
  const h = harness({ move: (_, index) => index === 0 ? gate.promise : undefined });
  const rolled = h.motion.roll();
  await h.flush();
  assert.equal(h.moves.length, 1);
  h.motion.beginDrag();
  h.classes.add('carried');
  const endsAtCancel = h.rollEnds.length;
  gate.resolve();
  await h.advance(3000);
  assert.equal(await rolled, false);
  assert.equal(h.moves.length, 1);
  assert.equal(h.rollEnds.length, endsAtCancel, 'old finally must not end a new action');
  assert.equal(h.classes.has('carried'), true);
  assert.equal(await h.motion.roll(), false, 'manual roll must not take over a live drag');
  assert.equal(h.moves.length, 1);
});

test('a replacement roll waits for the canceled native move and keeps all moves single-flight', async () => {
  const gate = deferred();
  const h = harness({ move: (_, index) => index === 0 ? gate.promise : undefined });
  const first = h.motion.roll();
  await h.flush();
  assert.equal(h.moves.length, 1);
  const replacement = h.motion.roll();
  await h.advance(300);
  assert.equal(h.moves.length, 1, 'new native move must wait for the pending one');
  assert.equal(h.rollStarts.length, 1);
  gate.resolve();
  await h.advance(3000);
  assert.equal(await first, false);
  assert.equal(await replacement, true);
  assert.equal(h.rollStarts.length, 2);
  assert.equal(h.position().x, 390);
  assert.equal(h.maxActiveMoves(), 1);
  assertInsideWorkArea(h);
});

test('a roll queued behind an old move is discarded when a drag starts before that move returns', async () => {
  const gate = deferred();
  const h = harness({ move: (_, index) => index === 0 ? gate.promise : undefined });
  const first = h.motion.roll();
  await h.flush();
  const queued = h.motion.roll();
  h.motion.beginDrag();
  h.classes.add('carried');
  gate.resolve();
  await h.advance(3000);
  assert.equal(await first, false);
  assert.equal(await queued, false);
  assert.equal(h.moves.length, 1);
  assert.equal(h.rollStarts.length, 1);
  assert.equal(h.classes.has('carried'), true);
});
