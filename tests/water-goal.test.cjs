const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

// Exercise the actual settings handlers against delayed native replies.
const source = fs.readFileSync(path.join(__dirname, '../src/main.js'), 'utf8');
function section(start, end) {
  const from = source.indexOf(start);
  const to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, `Missing production section: ${start}`);
  return source.slice(from, to);
}
function harness(nativeInvoke) {
  const elements = new Map();
  const feedback = [];
  const element = id => {
    if (!elements.has(id)) elements.set(id, {
      value: '1200', checked: true, textContent: '', disabled: false,
      style: {}, classList: { toggle() {} }, handlers: {},
      addEventListener(type, fn) { this.handlers[type] = fn; },
    });
    return elements.get(id);
  };
  const context = vm.createContext({
    document: { getElementById: element }, invoke: nativeInvoke,
    console: { error() {} }, showFeedback: (...args) => feedback.push(args),
    renderScheduleSlots() {},
  });
  vm.runInContext(`
    let waterConfig = { daily_goal_ml: 1200, workbench_path: 'shared.md', stats: { total_ml: 450 } };
    let editingWaterGoal = false, savingWaterGoal = false, waterGoalBase;
    let waterGoalRevision = 0, waterNextReminder = 0;
    let savingWaterSettings = Promise.resolve(), currentWaterMode = 'interval';
    ${section('document.getElementById("water-goal").addEventListener("input"', 'document.getElementById("water-cup-general").addEventListener("input"')}
    ${section('async function saveWaterConfig()', 'async function previewWaterReminder()')}
    ${section('async function updateWaterStats()', 'function startWaterCountdown()')}
  `, context);
  const run = code => vm.runInContext(code, context);
  const input = value => {
    element('water-goal').value = String(value);
    element('water-goal').handlers.input({ target: element('water-goal') });
  };
  return { run, input, element, feedback };
}
const status = goal => ({ daily_goal_ml: goal, total_ml: 450, progress_percent: 30, workbench_sync_enabled: true });
const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

test('an in-flight poll cannot snap back a goal being dragged', async () => {
  let reply;
  const h = harness(() => new Promise(resolve => { reply = resolve; }));
  const poll = h.run('updateWaterStats()');
  h.input(1500);
  reply(status(1200));
  await poll;
  assert.equal(h.element('water-goal').value, '1500');
  assert.equal(h.element('water-goal-value').textContent, '1500ml');
  assert.equal(h.element('water-goal-display').textContent, '1500');
  assert.equal(h.run('waterGoalBase'), 1200);
});

test('a successful shared-goal save ignores a late pre-edit poll', async () => {
  let oldReply, statusCalls = 0;
  const requests = [];
  const h = harness(async (command, args) => {
    if (command === 'get_water_status' && statusCalls++ === 0) return new Promise(resolve => { oldReply = resolve; });
    if (command === 'set_water_goal') {
      requests.push(JSON.parse(JSON.stringify(args)));
      return { daily_goal_ml: args.goalMl, workbench_path: 'shared.md', stats: { total_ml: 450 } };
    }
    return status(1500);
  });
  const oldPoll = h.run('updateWaterStats()');
  h.input(1500);
  await h.run('saveWaterGoal()');
  oldReply(status(1200));
  await oldPoll;
  assert.deepEqual(requests, [{ goalMl: 1500, expectedGoalMl: 1200 }]);
  assert.equal(h.run('waterConfig.daily_goal_ml'), 1500);
  assert.equal(h.run('waterConfig.stats.total_ml'), 450);
  assert.equal(h.element('water-goal').value, 1500);
  assert.equal(h.element('water-goal').disabled, false);
});

test('a concurrent phone edit restores the confirmed goal and allows retry', async () => {
  const h = harness(async command => {
    if (command === 'set_water_goal') throw '手机喝水目标刚刚变化，本次未保存。';
    if (command === 'get_water_config') return { daily_goal_ml: 1800, workbench_path: 'shared.md' };
    return status(1800);
  });
  h.input(1500);
  await h.run('saveWaterGoal()');
  assert.equal(h.element('water-goal').value, 1800);
  assert.equal(h.element('water-goal').disabled, false);
  assert.equal(h.run('editingWaterGoal || savingWaterGoal'), false);
  assert.match(h.feedback[0][0], /本次未保存/);
  h.input(1900);
  assert.equal(h.run('waterGoalBase'), 1800);
});

test('another settings save does not submit the uncommitted slider value', async () => {
  let submitted;
  const h = harness(async (command, args) => {
    if (command === 'save_water_config') submitted = args.newConfig;
    if (command === 'get_water_config') return { daily_goal_ml: 1200, workbench_path: 'shared.md' };
    return status(1200);
  });
  h.input(1500);
  await h.run('saveWaterConfig()');
  await flush();
  assert.equal(submitted.daily_goal_ml, 1200);
  assert.equal(h.element('water-goal').value, '1500');
});
