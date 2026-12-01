// Modified for Mouban: plush sprite poses and direct native drag interactions.
import { chooseEncouragement } from './encouragement.js';
import { createPetMotion } from './desktop-pet-motion.js';

// A stalled native reply must not keep the pet's drag or single-flight flags
// forever. Limit each request, rather than the user's total drag duration.
function invoke(command, ...args) {
  const reply = window.__TAURI__.core.invoke(command, ...args);
  if (!['get_desktop_pet_pointer_state', 'set_desktop_pet_caption', 'set_desktop_pet_hit_regions'].includes(command)) return reply;
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`Desktop pet command timed out: ${command}`)), 2500);
  });
  return Promise.race([reply, timeout]).finally(() => clearTimeout(timer));
}
const listen = (...args) => window.__TAURI__.event.listen(...args);
const petWindow = window.__TAURI__.window.getCurrentWindow();
const spirit = document.getElementById('spirit');
const spriteSource = document.getElementById('sprite-source');
const carriedSource = document.getElementById('carried-source');
const actionsSource = document.getElementById('actions-source');
const character = spirit.querySelector('.character');
const maskCanvas = document.createElement('canvas');
maskCanvas.width = 220;
maskCanvas.height = 240;
const maskContext = maskCanvas.getContext('2d', { willReadFrequently: true });
const menu = document.getElementById('pet-menu');
const replies = {
  petting: ['摸摸头，今天也辛苦啦。', '嘿嘿，我会一直陪着你。', '收到你的温柔啦。'],
  bouncing: ['蹦一下，把紧绷的心放松一点。', '小瞳充好电啦！'],
  rolling: ['打个滚，把烦恼抖掉一点点。', '小瞳翻个身，陪你换个心情。'],
  dancing: ['给你跳个小舞，开心一点点。', '忙里偷闲，也是认真生活。'],
  stretching: ['一起放松肩膀，慢慢呼吸。', '伸个懒腰，让身体松一口气。'],
};
let captionTimer;
let captionText = '';
let captionRevision = 0;
let captionSending = false;
let captionMuted = false;
let actionTimer;
let clickTimer;
let dragStart;
let dragSession;
let dragged = false;
let suppressClickUntil = 0;
let interacting = false;
let windowPosition;
let pendingAction;
let hitRevision = 0;
let hitUpdating = false;
let hitAnimationTimer;
let cachedHitKey;
let cachedBodyRegions;

function setPose(action = '') {
  spirit.className = `spirit${action ? ` ${action}` : ''}`;
  setCaptionMuted(action === 'bouncing');
  updateHitRegions();
}

// The decoration has its own click-through window; it never enlarges the pet's
// native mouse region or draws across its face. Serialize quick show/hide calls.
function setCaption(text = '') {
  captionText = text;
  sendCaption();
}

function setCaptionMuted(muted) {
  if (captionMuted === muted) return;
  captionMuted = muted;
  sendCaption();
}

function sendCaption() {
  captionRevision += 1;
  if (captionSending) return;
  captionSending = true;
  void (async () => {
    try {
      let sent;
      do {
        sent = captionRevision;
        try { await invoke('set_desktop_pet_caption', { text: captionMuted ? '' : captionText }); }
        catch (error) { console.warn('Desktop pet caption unavailable:', error); }
      } while (sent !== captionRevision);
    } finally { captionSending = false; }
  })();
}

function say(message, action = 'greeting') {
  clearTimeout(captionTimer);
  clearTimeout(actionTimer);
  // Update the desired text before a pose changes its temporary mute. Landing
  // always restores this current value, including its normal expiry timer.
  captionText = dragSession ? '' : message;
  if (dragSession) pendingAction = action;
  else {
    setPose(action);
    actionTimer = setTimeout(() => { if (!dragSession) setPose(); }, 4000);
  }
  setCaption(captionText);
  captionTimer = setTimeout(() => { setCaption(); }, 6000);
}

const motion = createPetMotion({
  spirit, say,
  onRollStart(direction) {
    clearTimeout(actionTimer);
    setPose(direction > 0 ? 'rolling rolling-right' : 'rolling');
  },
  onRollEnd() {
    if (!dragSession && spirit.classList.contains('rolling')) setPose();
  },
});

function setMenuVisible(visible) {
  menu.hidden = !visible;
  updateHitRegions();
}

function poseFrames() {
  if (spirit.classList.contains('running')) return [8, 9, 10, 11];
  if (spirit.classList.contains('carried')) return [4];
  if (spirit.classList.contains('landing')) return [5];
  if (spirit.classList.contains('stretching')) return [6];
  if (spirit.classList.contains('rolling') || spirit.classList.contains('dancing')) return [7];
  if (spirit.classList.contains('resting')) return [2];
  if (spirit.classList.contains('drinking')) return [3];
  if (['greeting', 'petting', 'bouncing'].some(action => spirit.classList.contains(action))) return [1];
  return [0];
}

function imageReady(source) {
  return source.complete && source.naturalWidth > 0 && source.naturalHeight > 0;
}

function poseSprite() {
  if (spirit.classList.contains('carried') && imageReady(carriedSource)) {
    return { source: carriedSource, rows: 1, frames: [0, 1, 2, 3] };
  }
  const actions = ['petting', 'stretching', 'dancing', 'rolling'];
  const row = actions.findIndex(action => spirit.classList.contains(action));
  if (row >= 0 && imageReady(actionsSource)) {
    return { source: actionsSource, rows: 4, frames: [0, 1, 2, 3].map(column => row * 4 + column) };
  }
  return { source: spriteSource, rows: 3, frames: poseFrames() };
}

function layoutCharacter(sprite) {
  if (!imageReady(sprite.source)) return;
  const ratio = (sprite.source.naturalWidth / 4) / (sprite.source.naturalHeight / sprite.rows);
  const shell = spirit.getBoundingClientRect();
  const height = Math.min(shell.height, shell.width / ratio);
  const width = height * ratio;
  character.style.width = `${width}px`;
  character.style.height = `${height}px`;
  character.style.left = `${(shell.width - width) / 2}px`;
  character.style.top = `${shell.height - height}px`;
}

function poseTransforms(style, width, height) {
  const current = new DOMMatrixReadOnly(style.transform === 'none' ? undefined : style.transform);
  const animation = character.getAnimations().find(item => item.effect.getKeyframes().some(frame => frame.transform));
  if (!animation) return { matrices: [current], key: style.transform };
  const frames = animation.effect.getKeyframes().filter(frame => frame.transform).map(frame =>
    new DOMMatrixReadOnly(frame.transform === 'none' ? undefined : frame.transform));
  const matrices = [frames[0]];
  for (let index = 1; index < frames.length; index += 1) {
    const previous = frames[index - 1];
    const next = frames[index];
    // Sample the complete path at no more than four pixels of corner movement,
    // rather than racing an 80 ms native crop against the WebView's next frame.
    const distance = Math.max(...[[0, 0], [width, 0], [0, height], [width, height]].map(([x, y]) =>
      Math.hypot((next.a - previous.a) * x + (next.c - previous.c) * y + next.e - previous.e,
        (next.b - previous.b) * x + (next.d - previous.d) * y + next.f - previous.f)));
    const samples = Math.max(1, Math.ceil(distance / 4));
    for (let sample = 1; sample <= samples; sample += 1) {
      const progress = sample / samples;
      matrices.push(new DOMMatrixReadOnly(['a', 'b', 'c', 'd', 'e', 'f'].map(key =>
        previous[key] + (next[key] - previous[key]) * progress)));
    }
  }
  return { matrices, key: animation.animationName };
}

// SetWindowRgn also crops the native window. Derive compact horizontal strips
// from the actual sprite silhouette so neither fur/accessories nor nearby apps
// are hidden behind a guessed full-window rectangle. No image pixels change.
function bodyHitRegions() {
  const sprite = poseSprite();
  if (!imageReady(sprite.source)) return [];
  layoutCharacter(sprite);
  const shell = spirit.getBoundingClientRect();
  const style = getComputedStyle(character);
  const frame = {
    left: shell.left + (parseFloat(style.left) || 0),
    top: shell.top + (parseFloat(style.top) || 0),
    width: parseFloat(style.width),
    height: parseFloat(style.height),
  };
  const trajectory = poseTransforms(style, frame.width, frame.height);
  const key = [spirit.className, sprite.source.id, sprite.source.naturalWidth, sprite.source.naturalHeight,
    frame.left, frame.top, frame.width, frame.height, style.transformOrigin, trajectory.key].join('|');
  if (key === cachedHitKey) return cachedBodyRegions;
  const [originX, originY] = style.transformOrigin.split(' ').map(parseFloat);
  maskContext.setTransform(1, 0, 0, 1, 0, 0);
  maskContext.clearRect(0, 0, 220, 240);
  const cellWidth = sprite.source.naturalWidth / 4;
  const cellHeight = sprite.source.naturalHeight / sprite.rows;
  for (const transform of trajectory.matrices) {
    maskContext.setTransform(1, 0, 0, 1, 0, 0);
    maskContext.translate(frame.left + originX, frame.top + originY);
    maskContext.transform(transform.a, transform.b, transform.c, transform.d, transform.e, transform.f);
    maskContext.translate(-originX, -originY);
    for (const index of sprite.frames) {
      maskContext.drawImage(sprite.source, (index % 4) * cellWidth, Math.floor(index / 4) * cellHeight,
        cellWidth, cellHeight, 0, 0, frame.width, frame.height);
    }
  }
  const pixels = maskContext.getImageData(0, 0, 220, 240).data;
  const rows = [];
  for (let y = 0; y < 240; y += 1) {
    let left = 220;
    let right = -1;
    for (let x = 0; x < 220; x += 1) {
      if (pixels[(y * 220 + x) * 4 + 3] < 48) continue;
      left = Math.min(left, x);
      right = x;
    }
    if (right >= 0) rows.push({ y, left, right });
  }
  const regions = [];
  if (rows.length) {
    const top = rows[0].y;
    const bottom = rows[rows.length - 1].y;
    const stripHeight = Math.max(8, Math.ceil((bottom - top + 1) / 23));
    for (let y = top; y <= bottom; y += stripHeight) {
      const strip = rows.filter(row => row.y >= y && row.y < y + stripHeight);
      if (!strip.length) continue;
      const left = Math.max(0, Math.min(...strip.map(row => row.left)) - 3);
      const right = Math.min(220, Math.max(...strip.map(row => row.right)) + 4);
      const stripTop = Math.max(0, y - 3);
      const stripBottom = Math.min(240, y + stripHeight + 3);
      regions.push({ x: left, y: stripTop, width: right - left, height: stripBottom - stripTop, shape: 'rect' });
    }
  }
  cachedHitKey = key;
  cachedBodyRegions = regions;
  return regions;
}

function hitRegions() {
  const regions = bodyHitRegions().slice();
  if (!menu.hidden) {
    const rect = menu.getBoundingClientRect();
    regions.push({ x: rect.left, y: rect.top, width: rect.width, height: rect.height, shape: 'rect' });
  }
  return regions;
}

function watchPoseGeometry() {
  clearTimeout(hitAnimationTimer);
  updateHitRegions();
  if (spirit.classList.length <= 1) return;
  // Complete pose trajectories are cached; all animation frames remain inside
  // one stable native silhouette until the action ends and idle tightens it.
  hitAnimationTimer = setTimeout(watchPoseGeometry, 80);
}
new MutationObserver(watchPoseGeometry).observe(spirit, { attributes: true, attributeFilter: ['class', 'style'] });

function updateHitRegions() {
  hitRevision += 1;
  if (hitUpdating) return;
  hitUpdating = true;
  void (async () => {
    try {
      let sent;
      do {
        sent = hitRevision;
        await invoke('set_desktop_pet_hit_regions', { regions: hitRegions() });
      } while (sent !== hitRevision);
    } catch (error) { console.warn('Desktop pet mouse targets unavailable:', error); }
    finally { hitUpdating = false; }
  })();
}

function sizeSprite() {
  if (!spriteSource.naturalWidth || !spriteSource.naturalHeight) return;
  const ratio = (spriteSource.naturalWidth / 4) / (spriteSource.naturalHeight / 3);
  const height = Math.min(180, 170 / ratio);
  spirit.style.width = `${height * ratio}px`;
  spirit.style.height = `${height}px`;
  spirit.style.left = `${(220 - height * ratio) / 2}px`;
  updateHitRegions();
}
spriteSource.addEventListener('load', sizeSprite);
if (spriteSource.complete) sizeSprite();
for (const [source, readyClass] of [[carriedSource, 'carried-ready'], [actionsSource, 'actions-ready']]) {
  const refresh = () => {
    document.body.classList.toggle(readyClass, imageReady(source));
    cachedHitKey = undefined;
    updateHitRegions();
  };
  source.addEventListener('load', refresh);
  source.addEventListener('error', refresh);
  if (source.complete) refresh();
}
window.addEventListener('resize', updateHitRegions);

character.addEventListener('animationend', event => {
  const endings = { hop: 'bouncing', 'petting-frames': 'petting', 'stretching-frames': 'stretching',
    'dancing-frames': 'dancing' };
  const action = endings[event.animationName];
  if (event.target !== character || !action || !spirit.classList.contains(action) || dragSession) return;
  clearTimeout(actionTimer);
  setPose();
});

async function interact(action) {
  if (interacting || dragSession || performance.now() < suppressClickUntil) return;
  clearTimeout(clickTimer);
  motion.stop();
  setMenuVisible(false);
  const messages = replies[action];
  say(messages[Math.floor(Math.random() * messages.length)], action === 'rolling' ? 'greeting' : action);
  if (action === 'rolling') void motion.roll();
  interacting = true;
  try { await invoke('pet_interact'); }
  catch (error) {
    console.error(error);
    if (action === 'rolling') setCaption('动作收到了，记录暂时没保存。');
    else say('摸摸收到了，记录暂时没保存。', action);
  }
  finally { interacting = false; }
}

function updateDragPose(dx, dy, stepX = 0) {
  if (!dragSession) return;
  const scale = Math.max(1, window.devicePixelRatio || 1);
  // Heading follows the latest movement, independently of which side of the
  // press point we are on. A stationary sample preserves the previous heading.
  if (Math.abs(stepX) >= 1) dragSession.facingLeft = stepX < 0;
  const carried = dy < -12 * scale && Math.abs(dy) > Math.abs(dx) * .65;
  // Once lifted, keep dangling while the user carries the pet sideways.
  if (carried || (dragSession.carried && dy < -4 * scale)) {
    dragSession.carried = true;
    if (!spirit.classList.contains('carried')) setPose('carried');
    return;
  }
  dragSession.carried = false;
  if (!spirit.classList.contains('running')) setPose('running');
  spirit.classList.toggle('running-left', dragSession.facingLeft);
}

function endDrag(session, failed = false, landing = true) {
  if (dragSession !== session) return;
  clearTimeout(session.timer);
  dragSession = null;
  dragStart = null;
  suppressClickUntil = performance.now() + 350;
  motion.endDrag();
  clearTimeout(actionTimer);
  if (failed) {
    pendingAction = null;
    say('可以再试着拖动我。');
    return;
  }
  if (!landing) { pendingAction = null; setPose(); return; }
  setPose('landing');
  actionTimer = setTimeout(() => {
    if (dragSession) return;
    const action = pendingAction;
    pendingAction = null;
    setPose(action || '');
    if (action) actionTimer = setTimeout(() => { if (!dragSession) setPose(); }, 3500);
  }, 320);
}

async function pollDrag(session) {
  if (dragSession !== session) return;
  try {
    const pointer = await invoke('get_desktop_pet_pointer_state');
    if (dragSession !== session) return;
    if (!pointer.pressed || (session.sawMoveLoop && !pointer.in_move_size)) {
      endDrag(session);
      return;
    }
    session.sawMoveLoop ||= pointer.in_move_size;
    if (!session.pointerOrigin) session.pointerOrigin = { x: pointer.x, y: pointer.y };
    const origin = session.pointerOrigin;
    const previous = session.lastPointer || origin;
    session.lastPointer = { x: pointer.x, y: pointer.y };
    // Once native window moves arrive, only their own position stream controls
    // heading. A delayed pointer reply must not undo a newer window reversal.
    const stepX = session.windowMoveObserved ? 0 : pointer.x - previous.x;
    updateDragPose(session.initialDx + pointer.x - origin.x, session.initialDy + pointer.y - origin.y, stepX);
    // Single-flight: schedule the next sample only after the native IPC returns.
    session.timer = setTimeout(() => { void pollDrag(session); }, 80);
  } catch (error) {
    if (dragSession !== session) return;
    console.warn('Desktop pet native drag state unavailable:', error);
    endDrag(session, true);
  }
}

function beginDrag(event) {
  dragged = true;
  clearTimeout(clickTimer);
  clearTimeout(actionTimer);
  pendingAction = null;
  setCaption();
  motion.beginDrag();
  const scale = Math.max(1, window.devicePixelRatio || 1);
  const firstStepX = (event.screenX - dragStart.x) * scale;
  const session = {
    origin: dragStart.position || windowPosition,
    lastWindowPosition: dragStart.position || windowPosition,
    windowMoveObserved: false,
    pointerOrigin: dragStart.pointerOrigin,
    initialDx: dragStart.pointerOrigin ? 0 : (event.screenX - dragStart.x) * scale,
    initialDy: dragStart.pointerOrigin ? 0 : (event.screenY - dragStart.y) * scale,
    sawMoveLoop: false,
    carried: false,
    facingLeft: firstStepX < 0,
  };
  dragSession = session;
  updateDragPose(session.initialDx, session.initialDy, firstStepX);
  // This promise resolves after posting the native move message, not on drop.
  void petWindow.startDragging().catch(error => {
    if (dragSession !== session) return;
    console.error(error);
    endDrag(session, true);
  });
  void pollDrag(session);
}

void petWindow.outerPosition().then(position => { windowPosition = position; }).catch(() => {});
void petWindow.onMoved(event => {
  const position = event.payload;
  windowPosition = position;
  if (!dragSession) return;
  dragSession.origin ||= position;
  const previous = dragSession.lastWindowPosition || dragSession.origin;
  dragSession.lastWindowPosition = position;
  if (position.x !== previous.x || position.y !== previous.y) dragSession.windowMoveObserved = true;
  updateDragPose(position.x - dragSession.origin.x, position.y - dragSession.origin.y, position.x - previous.x);
}).catch(error => { console.warn('Desktop pet move events unavailable:', error); });

spirit.addEventListener('pointerdown', event => {
  if (event.button !== 0 || dragSession) return;
  clearTimeout(clickTimer);
  setMenuVisible(false);
  dragStart = { x: event.screenX, y: event.screenY, position: windowPosition };
  const candidate = dragStart;
  dragged = false;
  void invoke('get_desktop_pet_pointer_state').then(pointer => {
    if (dragStart === candidate) candidate.pointerOrigin = { x: pointer.x, y: pointer.y };
  }).catch(() => {});
});
spirit.addEventListener('pointermove', event => {
  if (dragStart && !dragged && (event.buttons & 1)) {
    if (Math.hypot(event.screenX - dragStart.x, event.screenY - dragStart.y) < 5) return;
    beginDrag(event);
  }
});
// WebView loses its pointer stream during the Windows modal move loop. Neither
// pointercancel nor blur is a drop: native button/move-loop state decides that.
document.addEventListener('pointerup', () => { if (!dragSession) dragStart = null; });
document.addEventListener('pointercancel', () => { if (!dragSession) dragStart = null; });
spirit.addEventListener('click', event => {
  if (dragged || dragSession || performance.now() < suppressClickUntil) { dragged = false; return; }
  if (event.detail > 1) return;
  clearTimeout(clickTimer);
  if (event.detail === 0) { void interact('petting'); return; }
  clickTimer = setTimeout(() => { void interact('petting'); }, 250);
});
spirit.addEventListener('dblclick', () => {
  clearTimeout(clickTimer);
  if (dragged || dragSession || performance.now() < suppressClickUntil) { dragged = false; return; }
  void interact('bouncing');
});
spirit.addEventListener('contextmenu', event => {
  event.preventDefault();
  if (dragSession) return;
  clearTimeout(clickTimer);
  motion.stop();
  setMenuVisible(menu.hidden);
  setCaption();
});
document.addEventListener('keydown', event => { if (event.key === 'Escape') setMenuVisible(false); });
window.addEventListener('blur', () => {
  setMenuVisible(false);
  if (!dragSession) dragStart = null;
});
window.addEventListener('beforeunload', () => {
  clearTimeout(captionTimer);
  clearTimeout(actionTimer);
  clearTimeout(clickTimer);
  clearTimeout(hitAnimationTimer);
  setCaption();
  if (dragSession) endDrag(dragSession, false, false);
});
document.querySelectorAll('[data-action]').forEach(button => {
  button.addEventListener('click', () => { void interact(button.dataset.action); });
});
function updateRoamingUI() {
  const button = document.getElementById('toggle-roaming');
  button.textContent = `${motion.isRoaming() ? '✓' : '○'} 自由走动`;
  button.setAttribute('aria-checked', String(motion.isRoaming()));
}
document.getElementById('toggle-roaming').addEventListener('click', () => {
  motion.setRoaming(!motion.isRoaming());
  updateRoamingUI();
  setMenuVisible(false);
  say(motion.isRoaming() ? '我会偶尔走几步，鼠标过来就停。' : '好，我安静待在这里。');
});
updateRoamingUI();
document.getElementById('open-main').addEventListener('click', async () => {
  setMenuVisible(false);
  try { await invoke('show_main_window'); }
  catch (error) { console.error(error); say('暂时打不开主界面，请重试。'); }
});
document.getElementById('hide-pet').addEventListener('click', async event => {
  const button = event.currentTarget;
  button.disabled = true;
  motion.stop();
  try {
    const state = await invoke('set_desktop_pet_enabled', { enabled: false });
    if (state.error || state.visible) throw new Error(state.error || 'Desktop pet is still visible');
    setMenuVisible(false);
  } catch (error) {
    console.error(error);
    setMenuVisible(false);
    say('暂时无法隐藏，请重试。');
  } finally { button.disabled = false; }
});
document.getElementById('quit-app').addEventListener('click', async () => {
  motion.stop();
  try { await invoke('quit_app'); }
  catch (error) { console.error(error); say('退出没成功，请重试。'); }
});

async function initialize() {
  let previousWater = null;
  await listen('water-reminder', () => { motion.stop(); say(chooseEncouragement('water'), 'drinking'); });
  await listen('water-updated', event => {
    if (previousWater !== null && event.payload.total_ml > previousWater) {
      motion.stop();
      say('这几口水，也是在照顾自己。', 'drinking');
    }
    previousWater = event.payload.total_ml;
  });
  await listen('trigger-fullscreen', () => { motion.stop(); say(chooseEncouragement('rest'), 'resting'); });
  await listen('pet-updated', () => {
    if (!interacting) { motion.stop(); say('招呼收到啦，小瞳陪你慢慢来。', 'petting'); }
  });
  await listen('desktop-pet-changed', event => {
    if (!event.payload.visible) {
      clearTimeout(captionTimer);
      setCaption();
      if (dragSession) endDrag(dragSession, false, false);
      motion.stop();
      setMenuVisible(false);
    }
  });
  const status = await invoke('get_water_status');
  if (previousWater === null) previousWater = status.total_ml;
  say('点我摸摸头 · 双击蹦一下\n横着拖小跑 · 往上拎起来', 'greeting');
  updateHitRegions();
}
void initialize().catch(error => { console.error(error); say('我在这里，陪你慢慢来。'); });
