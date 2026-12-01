// Modified for Mouban: cancellable desktop walks and rolls in the current work area.
export function createPetMotion({ spirit, say, onRollStart = () => {}, onRollEnd = () => {} }) {
  const api = window.__TAURI__.window;
  const petWindow = api.getCurrentWindow();
  const preferenceKey = 'mouban.pet.roaming';
  let roaming = true;
  try { roaming = localStorage.getItem(preferenceKey) !== 'false'; } catch { /* Optional preference. */ }
  let revision = 0;
  let timer;
  let hovering = false;
  let suspended = document.hidden;
  let dragging = false;
  let rolling = false;
  let movement = Promise.resolve(false);

  function schedule() {
    clearTimeout(timer);
    if (!roaming || hovering || dragging || rolling || suspended || document.hidden) return;
    timer = setTimeout(() => { void start(false); }, 45000 + Math.random() * 45000);
  }

  function cancel() {
    revision += 1;
    clearTimeout(timer);
    finishRoll();
    // Native dragging owns the run/carried pose until the native button is up.
    if (!dragging) spirit.classList.remove('running', 'running-left');
  }

  function finishRoll() {
    if (!rolling) return;
    rolling = false;
    onRollEnd();
  }

  function canMove(token) {
    return token === revision && !dragging && !suspended && !document.hidden;
  }

  function stop() {
    cancel();
    schedule();
  }

  async function workArea(token) {
    if (!canMove(token) || !(await petWindow.isVisible())) return null;
    const [position, size, current] = await Promise.all([
      petWindow.outerPosition(), petWindow.outerSize(), api.currentMonitor()
    ]);
    let monitor = current;
    if (!monitor) {
      const monitors = await api.availableMonitors();
      // Choose the nearest work area if a disconnected display left the pet off screen.
      const distance = candidate => {
        const area = candidate.workArea;
        const x = Math.max(area.position.x, Math.min(position.x, area.position.x + area.size.width));
        const y = Math.max(area.position.y, Math.min(position.y, area.position.y + area.size.height));
        return Math.hypot(position.x - x, position.y - y);
      };
      monitor = monitors.sort((a, b) => distance(a) - distance(b))[0];
    }
    if (!monitor || !canMove(token)) return null;
    const area = monitor.workArea;
    const minX = area.position.x;
    const minY = area.position.y;
    const maxX = Math.max(minX, minX + area.size.width - size.width);
    const maxY = Math.max(minY, minY + area.size.height - size.height);
    const clampX = x => Math.max(minX, Math.min(x, maxX));
    const x = clampX(position.x);
    const y = Math.max(minY, Math.min(position.y, maxY));
    const scale = Number.isFinite(monitor.scaleFactor) && monitor.scaleFactor > 0 ? monitor.scaleFactor : 1;
    if (x !== position.x || y !== position.y) {
      await petWindow.setPosition(new api.PhysicalPosition(Math.round(x), Math.round(y)));
    }
    if (!canMove(token)) return null;
    return { x, y, minX, maxX, scale, clampX };
  }

  async function travel(token, x, y, destination, duration) {
    const started = performance.now();
    while (canMove(token)) {
      // Never enqueue another move before the previous native call has completed.
      if (!(await petWindow.isVisible()) || !canMove(token)) return false;
      const progress = Math.min((performance.now() - started) / duration, 1);
      const eased = progress * progress * (3 - 2 * progress);
      await petWindow.setPosition(new api.PhysicalPosition(Math.round(x + (destination - x) * eased), Math.round(y)));
      if (!canMove(token)) return false;
      if (progress === 1) return true;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    return false;
  }

  async function walk(token, manual) {
    const area = await workArea(token);
    if (!area) return false;
    const { x, y, minX, maxX, scale, clampX } = area;
    const distance = (manual ? 80 + Math.random() * 80 : 60 + Math.random() * 40) * scale;
    let direction = Math.random() < 0.5 ? -1 : 1;
    const room = direction < 0 ? x - minX : maxX - x;
    const otherRoom = direction < 0 ? maxX - x : x - minX;
    if (room < distance && otherRoom > room) direction *= -1;
    const destination = clampX(x + distance * direction);
    if (!canMove(token) || destination === x) return false;
    spirit.classList.add('running');
    spirit.classList.toggle('running-left', direction < 0);
    const duration = 2000 + Math.random() * 1000;
    return travel(token, x, y, destination, duration);
  }

  async function rollAlong(token) {
    const area = await workArea(token);
    if (!area) return false;
    const { x, y, minX, maxX, scale, clampX } = area;
    const distance = 110 * scale;
    let direction = Math.random() < 0.5 ? -1 : 1;
    const room = direction < 0 ? x - minX : maxX - x;
    const otherRoom = direction < 0 ? maxX - x : x - minX;
    if (room < distance && otherRoom > room) direction *= -1;
    const destination = clampX(x + distance * direction);
    if (!canMove(token) || destination === x) return false;
    rolling = true;
    onRollStart(direction);
    // Three .88 s sprite cycles; reverse their order for a clockwise right roll.
    return travel(token, x, y, destination, 2640);
  }

  function roll() {
    if (dragging || suspended || document.hidden) return Promise.resolve(false);
    cancel();
    const token = revision;
    movement = movement.catch(() => false).then(() => rollAlong(token)).catch(error => {
      console.warn('Desktop pet roll unavailable:', error);
      return false;
    }).finally(() => {
      if (token === revision) { finishRoll(); schedule(); }
    });
    return movement;
  }

  function start(manual) {
    if (dragging || suspended || document.hidden) return Promise.resolve(false);
    cancel();
    if (manual) say('伸伸小手，陪你跑两步。', 'running');
    const token = revision;
    // A rapid second request waits for the cancelled native move to finish.
    movement = movement.catch(() => false).then(() => walk(token, manual)).catch(error => {
      console.warn('Desktop pet motion unavailable:', error);
      if (manual && token === revision) say('这边暂时走不开，先陪你待一会儿。');
      return false;
    }).finally(() => {
      if (token === revision) {
        spirit.classList.remove('running', 'running-left');
        schedule();
      }
    });
    return movement;
  }

  spirit.addEventListener('pointerenter', () => {
    hovering = true;
    if (!rolling) stop();
  });
  spirit.addEventListener('pointerleave', () => { hovering = false; schedule(); });
  document.addEventListener('pointerdown', stop, true);
  document.addEventListener('keydown', stop, true);
  document.addEventListener('visibilitychange', () => {
    suspended = document.hidden;
    if (suspended) cancel(); else schedule();
  });
  window.addEventListener('beforeunload', cancel);
  void petWindow.onCloseRequested(() => { suspended = true; cancel(); }).catch(() => {});
  void window.__TAURI__.event.listen('desktop-pet-changed', event => {
    suspended = !event.payload.enabled || !event.payload.visible;
    if (suspended) cancel(); else schedule();
  }).catch(() => {});
  schedule();

  return {
    stop,
    roll,
    beginDrag() {
      dragging = true;
      cancel();
    },
    endDrag() {
      dragging = false;
      spirit.classList.remove('running', 'running-left');
      schedule();
    },
    setRoaming(enabled) {
      roaming = Boolean(enabled);
      try { localStorage.setItem(preferenceKey, String(roaming)); } catch { /* Optional preference. */ }
      if (roaming) schedule(); else cancel();
    },
    isRoaming: () => roaming
  };
}
