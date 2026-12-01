// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
import { waterWriteErrorMessage } from "./water-errors.js";
import { chooseEncouragement } from "./encouragement.js";

// This app serves static ES modules, so call the installed plugin directly.
const enableAutostart = () => invoke('enable_autostart');
const disableAutostart = () => invoke('plugin:autostart|disable');

// Tauri API - with fallback
const getTauriApi = () => {
  if (!window.__TAURI__) {
    console.error('Tauri API not available');
    return null;
  }
  return window.__TAURI__;
};

const invoke = async (...args) => {
  const tauri = getTauriApi();
  if (!tauri) throw new Error('Tauri API not available');
  return tauri.core.invoke(...args);
};

const listen = async (...args) => {
  const tauri = getTauriApi();
  if (!tauri) throw new Error('Tauri API not available');
  return tauri.event.listen(...args);
};

// State
let config = null;
let isPaused = false;
let displayPaused = false;
let eyeHealth = 100;
let severity = 1;
let continuousWorkSeconds = 0;
let nextReminderSeconds = 0;
let snoozeRemainingSeconds = 0;
let statusReceivedAt = 0;
let feedbackTimeout;
let savingSettings = Promise.resolve();

// Water state
let waterConfig = null;
let waterNextReminder = 0;
let savingWaterSettings = Promise.resolve();
let editingWaterGoal = false;
let savingWaterGoal = false;
let waterGoalBase;
let waterGoalRevision = 0;

// Pet state
let petData = null;
let desktopPetState = null;
let changingDesktopPet = false;
let desktopPetStateVersion = 0;

// Initialize
window.addEventListener("DOMContentLoaded", async () => {
  try {
    await loadConfig();
    await loadWaterConfig();
    await loadPetState();
    setupEventListeners();
    await setupFullscreenListener();
    await setupIdleListener();
    await setupNotificationListener();
    await setupResumeListener();
    await setupWaterNotificationListener();
    updateStatus();
    startLocalCountdown();
    startWaterCountdown();
  } catch (e) {
    console.error("Failed to initialize:", e);
    showFeedback("连接程序失败，请重新打开 Mouban。", true);
  }
});

async function loadConfig() {
  try {
    config = await invoke("get_config");
    isPaused = !config.run_in_tray;
    applyConfigToUI();
    
    // Change OS autostart only when the user changes its switch.
  } catch (e) {
    console.error("Failed to load config:", e);
  }
}

function applyConfigToUI() {
  if (!config) return;
  
  document.getElementById("idle-threshold").value = config.idle_threshold;
  document.getElementById("idle-threshold-value").textContent = `${config.idle_threshold}分钟`;
  
  document.getElementById("break-duration").value = config.break_duration;
  document.getElementById("break-duration-value").textContent = `${config.break_duration}秒`;
  
  document.getElementById("auto-start").checked = config.auto_start;
  
  // Theme
  document.querySelectorAll(".theme-btn").forEach(btn => {
    btn.classList.toggle("active", btn.dataset.color === config.theme_color);
  });
  
  // AI
  document.getElementById("ai-enabled").checked = config.ai?.enabled || false;
  toggleAiConfig(config.ai?.enabled || false);
  
  if (config.ai) {
    document.getElementById("ai-provider").value = config.ai.provider || "siliconflow";
    document.getElementById("api-base-url").value = config.ai.api_base_url || "";
    document.getElementById("api-key").value = config.ai.api_key || "";
    document.getElementById("model").value = config.ai.model || "";
    document.getElementById("preferred-style").value = config.ai.preferred_style || "balanced";
    updateApiBaseUrlVisibility(config.ai.provider || "siliconflow");
  }
  
  document.getElementById("break-count").textContent = config.break_count_today || 0;

  // 白名单
  whitelistApps = config.whitelist_apps || [];
  renderWhitelist();
}

async function loadPetState() {
  try {
    petData = await invoke("get_pet_state");
    updatePetUI();
  } catch (e) {
    console.error("Failed to load pet state:", e);
  }
}

function updateDesktopPetUI(state = desktopPetState) {
  if (state) {
    if (desktopPetState && state.revision < desktopPetState.revision) return;
    desktopPetState = state;
    desktopPetStateVersion += 1;
  }
  const toggle = document.getElementById("toggle-desktop-pet");
  const pending = changingDesktopPet || desktopPetState?.pending;
  const visible = desktopPetState?.visible ?? false;
  toggle.textContent = pending ? "处理中…" : visible ? "隐藏桌宠" : "显示桌宠";
  toggle.disabled = Boolean(pending || !desktopPetState);
  toggle.setAttribute("aria-pressed", String(visible));
  toggle.setAttribute("aria-busy", String(Boolean(pending)));
  if (desktopPetState && config) config.desktop_pet = { enabled: desktopPetState.enabled };
}

async function refreshDesktopPetState() {
  const version = desktopPetStateVersion;
  try {
    const state = await invoke("get_desktop_pet_state");
    if (version === desktopPetStateVersion) updateDesktopPetUI(state);
  } catch (error) {
    console.error("Could not read desktop companion state:", error);
    showFeedback("桌宠状态暂时未连接，重新打开窗口可重试。", true);
  }
}

function updatePetUI() {
  if (!petData) return;
  
  document.getElementById("header-pet-info").textContent = 
    `${petData.name || "小瞳"} · 陪你喝水和休息`;
  updateDesktopPetUI();
}

function setupEventListeners() {
  document.querySelectorAll(".page-tab").forEach(button => {
    button.addEventListener("click", () => selectPage(button.dataset.view));
  });
  document.querySelectorAll("[data-snooze]").forEach(button => {
    button.addEventListener("click", () => snoozeBreak(Number(button.dataset.snooze)));
  });
  const petAvatar = document.getElementById("pet-avatar-header");
  petAvatar.setAttribute("role", "button");
  petAvatar.setAttribute("tabindex", "0");
  petAvatar.setAttribute("aria-label", "与休息伙伴打招呼");
  petAvatar.addEventListener("keydown", event => {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      petInteract();
    }
  });
  // 基础设置 - 自动保存
  document.getElementById("idle-threshold").addEventListener("input", (e) => {
    document.getElementById("idle-threshold-value").textContent = `${e.target.value}分钟`;
  });
  document.getElementById("idle-threshold").addEventListener("change", saveConfigAuto);
  
  document.getElementById("break-duration").addEventListener("input", (e) => {
    document.getElementById("break-duration-value").textContent = `${e.target.value}秒`;
  });
  document.getElementById("break-duration").addEventListener("change", saveConfigAuto);
  
  document.getElementById("auto-start").addEventListener("change", saveConfigAuto);
  
  document.querySelectorAll(".theme-btn").forEach(btn => {
    btn.addEventListener("click", () => {
      document.querySelectorAll(".theme-btn").forEach(b => b.classList.remove("active"));
      btn.classList.add("active");
      saveConfigAuto();
    });
  });
  
  // AI
  document.getElementById("ai-enabled").addEventListener("change", (e) => {
    toggleAiConfig(e.target.checked);
    saveConfigAuto();
  });
  
  document.getElementById("ai-provider").addEventListener("change", (e) => {
    updateApiBaseUrlVisibility(e.target.value);
    updateDefaultModel(e.target.value);
    saveConfigAuto();
  });
  
  document.getElementById("api-base-url").addEventListener("change", saveConfigAuto);
  document.getElementById("api-key").addEventListener("change", saveConfigAuto);
  document.getElementById("model").addEventListener("change", saveConfigAuto);
  document.getElementById("preferred-style").addEventListener("change", saveConfigAuto);
  
  // 测试AI连接
  document.getElementById("test-ai-btn").addEventListener("click", testAiConnection);
  
  // API密钥明文切换
  document.getElementById("toggle-api-key").addEventListener("click", () => {
    const input = document.getElementById("api-key");
    const btn = document.getElementById("toggle-api-key");
    if (input.type === "password") {
      input.type = "text";
      btn.textContent = "🙈";
    } else {
      input.type = "password";
      btn.textContent = "👁️";
    }
  });

  // 白名单管理
  initWhitelistSuggestions();

  // 按钮
  document.getElementById("toggle-pause").addEventListener("click", togglePause);
  document.getElementById("test-break").addEventListener("click", testBreak);
  document.getElementById("drink-water-btn").addEventListener("click", drinkWater);
  document.getElementById("toggle-desktop-pet").addEventListener("click", async event => {
    if (changingDesktopPet || !desktopPetState) return;
    changingDesktopPet = true;
    const enabled = !desktopPetState.visible;
    updateDesktopPetUI();
    try {
      const state = await invoke("set_desktop_pet_enabled", { enabled });
      updateDesktopPetUI(state);
      if (state.error || state.visible !== enabled) throw new Error(state.error || "Desktop pet window did not change");
      showFeedback(enabled ? "小瞳来了：点一下摸摸头，横着拖会小跑，向上拖会拎起来。" : "桌宠已隐藏，提醒继续运行。");
    } catch (error) {
      console.error("Could not change desktop companion:", error);
      showFeedback("暂时无法调整桌宠，请重试。", true);
      try { updateDesktopPetUI(await invoke("get_desktop_pet_state")); }
      catch (stateError) { console.error("Could not read desktop companion state:", stateError); }
    } finally {
      changingDesktopPet = false;
      updateDesktopPetUI();
    }
  });
  document.getElementById("next-encouragement").addEventListener("click", nextEncouragement);
  nextEncouragement();
  
  // 宠物互动
  document.getElementById("pet-avatar-header").addEventListener("click", petInteract);
  
  // 喝水设置
  document.getElementById("water-enabled").addEventListener("change", (e) => {
    toggleWaterConfig(e.target.checked);
    saveWaterConfig();
  });
  
  document.getElementById("water-interval").addEventListener("input", (e) => {
    document.getElementById("water-interval-value").textContent = `${e.target.value}分钟`;
  });
  document.getElementById("water-interval").addEventListener("change", saveWaterConfig);
  
  document.getElementById("water-goal").addEventListener("input", (e) => {
    if (!editingWaterGoal) waterGoalBase = waterConfig.daily_goal_ml;
    editingWaterGoal = true;
    waterGoalRevision += 1;
    document.getElementById("water-goal-value").textContent = `${e.target.value}ml`;
    document.getElementById("water-goal-display").textContent = e.target.value;
  });
  document.getElementById("water-goal").addEventListener("change", saveWaterGoal);
  
  document.getElementById("water-cup-general").addEventListener("input", (e) => {
    document.getElementById("water-cup-general-value").textContent = `${e.target.value}ml`;
  });
  document.getElementById("water-cup-general").addEventListener("change", saveWaterConfig);
  
  document.getElementById("water-start-hour").addEventListener("change", saveWaterConfig);
  document.getElementById("water-end-hour").addEventListener("change", saveWaterConfig);
  document.getElementById("water-preview-btn").addEventListener("click", previewWaterReminder);
}

function toggleAiConfig(show) {
  const aiConfig = document.getElementById("ai-config");
  aiConfig.classList.toggle("hidden", !show);
}

function updateApiBaseUrlVisibility(provider) {
  const row = document.getElementById("api-base-url-row");
  const defaultUrls = {
    siliconflow: "https://api.siliconflow.cn/v1",
    openai: "https://api.openai.com/v1",
    deepseek: "https://api.deepseek.com/v1",
    ollama: "http://localhost:11434/v1",
    custom: ""
  };
  
  if (provider === "custom") {
    row.style.display = "flex";
    document.getElementById("api-base-url").placeholder = "输入API地址";
  } else {
    row.style.display = "none";
    document.getElementById("api-base-url").value = defaultUrls[provider] || "";
  }
}

// 白名单管理
let whitelistApps = [];

// 应用图标映射表
const APP_ICON_MAP = {
  "腾讯会议": "📹",
  "zoom": "🎥",
  "teams": "💬",
  "skype": "📞",
  "钉钉": "📌",
  "飞书": "📄",
  "腾讯QQ": "🐧",
  "微信": "💚",
  "企业微信": "🏢",
  "slack": "💬",
  "webex": "🌐",
  "go to meeting": "🤝",
  "google meet": "📅",
  "notion": "📓",
  "obsidian": "💜",
  "figma": "🎨",
  "photoshop": "🖼️",
  "illustrator": "✏️",
  "premiere": "🎬",
  "after effects": "✨",
  "blender": "🧊",
  "unity": "🎮",
  "unreal": "🎯",
  "visual studio": "💻",
  "visual studio code": "📝",
  "vs code": "📝",
  "code": "📝",
  "intellij": "🧠",
  "idea": "🧠",
  "pycharm": "🐍",
  "webstorm": "🌊",
  "clion": "🔧",
  "goland": "🐹",
  "rustrover": "🦀",
  "cursor": "🖱️",
  "vim": "📏",
  "neovim": "📝",
  "terminal": "⬛",
  "powershell": "⚡",
  "cmd": "⬛",
  "chrome": "🌐",
  "edge": "🔵",
  "firefox": "🦊",
  "safari": "🧭",
  "bilibili": "📺",
  "youtube": "▶️",
  "netflix": "🎬",
  "spotify": "🎵",
  "qq音乐": "🎵",
  "网易云音乐": "🎵",
  " steam": "🎮",
  "epic games": "🎮",
};

// 推荐应用列表（按分类）
const SUGGESTED_APPS = [
  { category: "视频会议", apps: [
    { name: "腾讯会议", icon: "📹" },
    { name: "Zoom", icon: "🎥" },
    { name: "Teams", icon: "💬" },
    { name: "Skype", icon: "📞" },
    { name: "钉钉", icon: "📌" },
    { name: "飞书", icon: "📄" },
    { name: "Webex", icon: "🌐" },
    { name: "Google Meet", icon: "📅" },
  ]},
  { category: "即时通讯", apps: [
    { name: "微信", icon: "💚" },
    { name: "腾讯QQ", icon: "🐧" },
    { name: "企业微信", icon: "🏢" },
    { name: "Slack", icon: "💬" },
  ]},
  { category: "开发工具", apps: [
    { name: "Visual Studio Code", icon: "📝" },
    { name: "IntelliJ IDEA", icon: "🧠" },
    { name: "PyCharm", icon: "🐍" },
    { name: "Cursor", icon: "🖱️" },
    { name: "Terminal", icon: "⬛" },
  ]},
  { category: "设计创作", apps: [
    { name: "Figma", icon: "🎨" },
    { name: "Photoshop", icon: "🖼️" },
    { name: "Premiere", icon: "🎬" },
    { name: "Blender", icon: "🧊" },
  ]},
  { category: "影音娱乐", apps: [
    { name: "Bilibili", icon: "📺" },
    { name: "YouTube", icon: "▶️" },
    { name: "Spotify", icon: "🎵" },
    { name: "网易云音乐", icon: "🎵" },
    { name: "Steam", icon: "🎮" },
  ]},
  { category: "浏览器", apps: [
    { name: "Chrome", icon: "🌐" },
    { name: "Edge", icon: "🔵" },
    { name: "Firefox", icon: "🦊" },
  ]},
];

// 获取应用图标
function getAppIcon(appName) {
  const lower = appName.toLowerCase();
  // 先精确匹配
  if (APP_ICON_MAP[appName]) return APP_ICON_MAP[appName];
  if (APP_ICON_MAP[lower]) return APP_ICON_MAP[lower];
  // 模糊匹配
  for (const [key, icon] of Object.entries(APP_ICON_MAP)) {
    if (lower.includes(key) || key.includes(lower)) return icon;
  }
  return "📱";
}

function renderWhitelist() {
  const container = document.getElementById("whitelist-apps");
  document.getElementById("whitelist-count").textContent = `${whitelistApps.length} 个`;
  const previewApps = whitelistApps.slice(0, 3);
  document.getElementById("whitelist-preview").innerHTML = previewApps.map(app => `<span>${getAppIcon(app)}</span>`).join("");
  const previewNames = document.getElementById("whitelist-preview-names");
  previewNames.textContent = previewApps.length ? `${previewApps.join("、")}${whitelistApps.length > 3 ? "等" : ""}` : "还没有添加应用";
  previewNames.title = whitelistApps.join("、");
  if (whitelistApps.length === 0) {
    container.innerHTML = '<p class="whitelist-empty-hint">添加开会、演示时不希望被打断的应用。<br>名单为空时，提醒照常进行。</p>';
    return;
  }
  container.innerHTML = whitelistApps.map((app, index) => `
    <div class="whitelist-tag" role="listitem" data-index="${index}" title="${escapeAttr(app)}">
      <span class="whitelist-app-icon" aria-hidden="true">${getAppIcon(app)}</span>
      <span class="app-name">${escapeHtml(app)}</span>
      <button class="remove-btn" data-remove="${index}" type="button" aria-label="${escapeAttr(`移除 ${app}`)}">×</button>
    </div>
  `).join("");
}

function escapeHtml(text) {
  const div = document.createElement("div");
  div.textContent = text;
  return div.innerHTML;
}

function escapeAttr(text) {
  return text.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/'/g, "&#39;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

function addWhitelistApp(appName) {
  const input = document.getElementById("whitelist-input");
  const name = (appName || input.value).trim();
  if (name && !whitelistApps.some(a => a.toLowerCase() === name.toLowerCase())) {
    whitelistApps.push(name);
    document.getElementById("whitelist-manager").open = true;
    renderWhitelist();
    saveConfigAuto();
  }
  input.value = "";
  hideSuggestions();
}

function removeWhitelistApp(index) {
  whitelistApps.splice(index, 1);
  renderWhitelist();
  saveConfigAuto();
}

// 推荐应用下拉
function showSuggestions(filter = "") {
  const container = document.getElementById("whitelist-suggestions");
  const filterLower = filter.toLowerCase();

  // 过滤掉已添加的
  const addedLower = whitelistApps.map(a => a.toLowerCase());

  let html = "";
  let hasAny = false;

  for (const group of SUGGESTED_APPS) {
    const filteredApps = group.apps.filter(app =>
      !addedLower.includes(app.name.toLowerCase()) &&
      (!filterLower || app.name.toLowerCase().includes(filterLower))
    );
    if (filteredApps.length === 0) continue;
    hasAny = true;
    html += `<div class="suggestions-category-label">${escapeHtml(group.category)}</div>`;
    for (const app of filteredApps) {
      html += `<button class="whitelist-suggestion-item" data-app-name="${escapeAttr(app.name)}" type="button">
        <span class="suggestion-icon">${app.icon}</span>
        <span class="suggestion-name">${escapeHtml(app.name)}</span>
        <span class="suggestion-category">${escapeHtml(group.category)}</span>
      </button>`;
    }
  }

  if (!hasAny) {
    html = '<div class="suggestions-category-label" style="padding:12px;text-align:center;">无匹配应用，直接回车添加</div>';
  }

  container.innerHTML = html;
  container.classList.remove("hidden");
}

function hideSuggestions() {
  document.getElementById("whitelist-suggestions").classList.add("hidden");
}

function initWhitelistSuggestions() {
  const input = document.getElementById("whitelist-input");
  const suggestionsEl = document.getElementById("whitelist-suggestions");

  document.getElementById("whitelist-add-btn").addEventListener("click", () => {
    if (input.value.trim()) addWhitelistApp();
    else { input.focus(); showSuggestions(); }
  });
  const manager = document.getElementById("whitelist-manager");
  document.getElementById("whitelist-open-add").addEventListener("click", () => {
    manager.open = true;
    input.focus();
  });
  manager.addEventListener("toggle", () => {
    if (!manager.open) hideSuggestions();
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Escape") hideSuggestions();
  });

  // 点击输入框时显示推荐
  input.addEventListener("focus", () => {
    showSuggestions(input.value.trim());
  });

  // 输入时过滤
  input.addEventListener("input", () => {
    const val = input.value.trim();
    showSuggestions(val);
  });

  // 回车添加
  input.addEventListener("keypress", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      addWhitelistApp();
    }
  });

  // 事件委托：点击推荐项添加
  suggestionsEl.addEventListener("click", (e) => {
    const item = e.target.closest(".whitelist-suggestion-item");
    if (item) {
      e.preventDefault();
      const appName = item.getAttribute("data-app-name");
      if (appName) addWhitelistApp(appName);
    }
  });

  // 点击外部关闭
  document.addEventListener("mousedown", (e) => {
    if (!e.target.closest(".whitelist-input-wrap")) {
      hideSuggestions();
    }
  });

  // 事件委托：删除白名单标签
  document.getElementById("whitelist-apps").addEventListener("click", (e) => {
    const btn = e.target.closest(".remove-btn");
    if (btn) {
      const index = parseInt(btn.getAttribute("data-remove"), 10);
      if (!isNaN(index)) removeWhitelistApp(index);
    }
  });
}

function updateDefaultModel(provider) {
  const modelInput = document.getElementById("model");
  const defaults = {
    siliconflow: "Qwen/Qwen2.5-7B-Instruct",
    openai: "gpt-3.5-turbo",
    deepseek: "deepseek-chat",
    ollama: "llama3",
    custom: ""
  };
  modelInput.value = defaults[provider] || "";
}

async function testAiConnection() {
  const resultEl = document.getElementById("ai-test-result");
  const btn = document.getElementById("test-ai-btn");
  
  btn.disabled = true;
  btn.style.opacity = "0.5";
  resultEl.classList.remove("hidden", "success", "error");
  resultEl.textContent = "正在保存配置并连接...";
  
  try {
    // 先保存当前配置
    await saveConfigAuto();
    // 再测试连接（从 state 读取最新配置）
    await invoke("test_api_connection");
    resultEl.classList.add("success");
    resultEl.textContent = "✅ 连接成功！模型响应正常";
  } catch (e) {
    resultEl.classList.add("error");
    resultEl.textContent = `❌ 连接失败: ${e}`;
  }
  
  btn.disabled = false;
  btn.style.opacity = "1";
}

function toggleWaterConfig(show) {
  const waterConfigEl = document.getElementById("water-config");
  waterConfigEl.classList.toggle("hidden", !show);
}

function saveConfigAuto() {
  savingSettings = savingSettings.then(saveSettings).catch(error => {
    console.error("Failed to save settings:", error);
    showFeedback("设置未保存，请重试。", true);
  });
}

async function saveSettings() {
  if (!config) return;
  config = await invoke("get_config");
  
  const autoStartEnabled = document.getElementById("auto-start").checked;
  
  const newConfig = {
    ...config,
    idle_threshold: parseInt(document.getElementById("idle-threshold").value),
    break_duration: parseInt(document.getElementById("break-duration").value),
    auto_start: autoStartEnabled,
    theme_color: document.querySelector(".theme-btn.active")?.dataset.color || "#E8F4F8",
    whitelist_apps: whitelistApps,
    ai: {
      ...config.ai,
      enabled: document.getElementById("ai-enabled").checked,
      provider: document.getElementById("ai-provider").value,
      api_base_url: document.getElementById("api-base-url").value,
      api_key: document.getElementById("api-key").value,
      model: document.getElementById("model").value,
      preferred_style: document.getElementById("preferred-style").value,
    },
  };
  
  try {
    // Avoid changing the OS startup registration on unrelated settings edits.
    if (autoStartEnabled !== config.auto_start) {
      if (autoStartEnabled) {
        await enableAutostart();
      } else {
        await disableAutostart();
      }
    }
    await invoke("save_config", { newConfig });
    config = await invoke("get_config");
    applyIdleStatus(await invoke("get_status"));
    showFeedback("已保存");
  } catch (e) {
    console.error("Failed to save config:", e);
    showFeedback("设置未保存，请重试。", true);
    await loadConfig();
  }
}

async function togglePause() {
  const button = document.getElementById("toggle-pause");
  button.disabled = true;
  try {
    await invoke("toggle_pause");
    applyIdleStatus(await invoke("get_status"));
  } catch (e) {
    console.error("Failed to toggle pause:", e);
    showFeedback("暂停状态未改变，请重试。", true);
  } finally {
    button.disabled = false;
  }
}

async function snoozeBreak(minutes) {
  const buttons = document.querySelectorAll("[data-snooze]");
  buttons.forEach(button => { button.disabled = true; });
  try {
    const status = await invoke("snooze_break", { minutes });
    applyIdleStatus(status);
    showFeedback(`${minutes} 分钟后再提醒，先忙手头的事。`);
  } catch (error) {
    console.error("Failed to snooze:", error);
    showFeedback("未能延后提醒，请重试。", true);
  } finally {
    buttons.forEach(button => { button.disabled = false; });
  }
}

function nextEncouragement() {
  const text = document.getElementById("encouragement-text");
  text.textContent = chooseEncouragement("home", text.textContent);
}

function showFeedback(message, persistent = false) {
  const feedback = document.getElementById("feedback");
  clearTimeout(feedbackTimeout);
  feedback.textContent = message;
  feedback.classList.remove("hidden");
  feedbackTimeout = setTimeout(() => feedback.classList.add("hidden"), persistent ? 6500 : 2600);
}

async function testBreak() {
  const button = document.getElementById("test-break");
  button.disabled = true;
  try {
    await invoke("show_fullscreen", { 
      forced: false, 
      severity: 1, 
      eyeHealth,
      skipHistoryJson: null,
      totalSkippedSeconds: 0
    });
  } catch (e) {
    console.error("Failed to test break:", e);
    showFeedback("未能打开休息页，请重试。", true);
  } finally {
    button.disabled = false;
  }
}

async function petInteract() {
  try {
    await invoke("pet_interact");
    petData = await invoke("get_pet_state");
    updatePetUI();
    showFeedback(`${petData.name || "小萌"} 收到你的招呼了。`);
  } catch (e) {
    console.error("Failed to interact with pet:", e);
  }
}

function updateStatus() {
  const statusText = document.getElementById("status-text");
  const statusDot = document.getElementById("status-dot");
  const toggleBtn = document.getElementById("toggle-pause");

  if (isPaused) {
    statusText.textContent = "本次已暂停";
    statusDot.classList.remove("active");
    toggleBtn.textContent = "开始";
  } else if (displayPaused) {
    statusText.textContent = "屏幕休眠 · 自动暂停";
    statusDot.classList.remove("active");
    toggleBtn.textContent = "暂停";
  } else {
    statusText.textContent = snoozeRemainingSeconds > 0 ? "已延后提醒" : "提醒已开启";
    statusDot.classList.add("active");
    toggleBtn.textContent = "暂停";
  }
  document.getElementById("reminder-label").textContent = isPaused ? "下次亮屏后自动恢复" : displayPaused ? "亮屏并解锁后继续计时" : snoozeRemainingSeconds > 0 ? "稍后提醒倒计时" : "距离下一次休息";
  document.getElementById("snooze-caption").textContent = isPaused ? "手动暂停只在本次亮屏期间生效。" : snoozeRemainingSeconds > 0 ? "到时会再提醒，也可以继续延后。" : "手头有事，就把提醒稍后一点。";
  renderCountdown();
}

// ==================== 空闲状态监听 ====================

async function setupIdleListener() {
  await listen("pet-updated", event => { petData = event.payload; updatePetUI(); });
  await listen("desktop-pet-changed", event => {
    updateDesktopPetUI(event.payload);
  });
  await refreshDesktopPetState();
  window.addEventListener("focus", refreshDesktopPetState);
  await listen("idle-status", event => applyIdleStatus(event.payload));

  try {
    applyIdleStatus(await invoke("get_status"));
  } catch (e) {
    console.error("Failed to get status:", e);
  }
}

function applyIdleStatus(status) {
  isPaused = status.paused;
  displayPaused = Boolean(status.display_paused);
  eyeHealth = status.eye_health ?? 100;
  severity = status.severity ?? 1;
  continuousWorkSeconds = status.continuous_work_seconds ?? 0;
  nextReminderSeconds = status.next_reminder_seconds ?? 0;
  snoozeRemainingSeconds = status.snooze_remaining_seconds ?? 0;
  statusReceivedAt = Date.now();
  document.getElementById("eye-health").textContent = `${eyeHealth}%`;
  document.getElementById("break-count").textContent = status.break_count_today ?? config?.break_count_today ?? 0;
  if (status.pet) {
    petData = status.pet;
    updatePetUI();
  }
  updateStatus();
}

function renderCountdown() {
  // Interpolate only until the next backend tick; sleep/resume cannot invent work time.
  const elapsed = isPaused || displayPaused || !statusReceivedAt ? 0 : Math.min(10, Math.floor((Date.now() - statusReceivedAt) / 1000));
  const work = continuousWorkSeconds + elapsed;
  const remaining = Math.max(0, nextReminderSeconds - elapsed);
  document.getElementById("continuous-work-time").textContent = `${Math.floor(work / 60)}分${work % 60}秒`;
  document.getElementById("next-reminder").textContent = isPaused ? "已暂停" : displayPaused ? "自动暂停" : remaining > 0 ? `${String(Math.floor(remaining / 60)).padStart(2, "0")}:${String(remaining % 60).padStart(2, "0")}` : "稍作休息";
}

function startLocalCountdown() {
  setInterval(renderCountdown, 1000);
}

// ==================== 喝水提醒 ====================

let currentWaterMode = "schedule"; // "schedule" | "interval"

async function loadWaterConfig() {
  try {
    waterConfig = await invoke("get_water_config");
    applyWaterConfigToUI();
    updateWaterStats();
  } catch (e) {
    console.error("Failed to load water config:", e);
  }
}

function applyWaterConfigToUI() {
  if (!waterConfig) return;
  
  document.getElementById("water-enabled").checked = waterConfig.enabled;
  toggleWaterConfig(waterConfig.enabled);
  
  // 设置模式
  currentWaterMode = waterConfig.schedule_enabled ? "schedule" : "interval";
  setWaterModeUI(currentWaterMode);
  
  // 通用设置
  const cupVal = waterConfig.cup_size_ml || 250;
  document.getElementById("water-cup-general").value = cupVal;
  document.getElementById("water-cup-general-value").textContent = `${cupVal}ml`;
  
  // 间隔模式设置
  document.getElementById("water-interval").value = waterConfig.interval_minutes;
  document.getElementById("water-interval-value").textContent = `${waterConfig.interval_minutes}分钟`;
  document.getElementById("water-goal").value = waterConfig.daily_goal_ml;
  document.getElementById("water-goal-value").textContent = `${waterConfig.daily_goal_ml}ml`;
  document.getElementById("water-goal-display").textContent = waterConfig.daily_goal_ml;
  document.getElementById("water-goal").disabled = savingWaterGoal;
  document.getElementById("water-goal").title = waterConfig.workbench_path ? "目标与手机工作台同步，两端都可以调整。" : "";
  document.getElementById("water-start-hour").value = waterConfig.start_hour;
  document.getElementById("water-end-hour").value = waterConfig.end_hour;
}

function setWaterMode(mode) {
  currentWaterMode = mode;
  setWaterModeUI(mode);
  saveWaterConfig();
}

function setWaterModeUI(mode) {
  const scheduleBtn = document.getElementById("mode-schedule");
  const intervalBtn = document.getElementById("mode-interval");
  const schedulePanel = document.getElementById("schedule-panel");
  const intervalPanel = document.getElementById("interval-panel");
  
  scheduleBtn.classList.toggle("active", mode === "schedule");
  intervalBtn.classList.toggle("active", mode === "interval");
  schedulePanel.classList.toggle("hidden", mode !== "schedule");
  intervalPanel.classList.toggle("hidden", mode !== "interval");
}
window.setWaterMode = setWaterMode;

function renderScheduleSlots(slots) {
  const container = document.getElementById("schedule-list");
  if (!container || !slots || slots.length === 0) {
    if (container) container.innerHTML = '<div class="schedule-empty">暂无排班数据</div>';
    return;
  }
  
  container.innerHTML = slots.map(slot => {
    const stateClass = slot.completed ? 'slot-completed' : (slot.is_current ? 'slot-current' : 'slot-pending');
    const stateIcon = slot.completed ? '✅' : (slot.is_current ? '⏰' : '⬜');
    const currentBadge = slot.is_current ? '<span class="slot-badge">当前</span>' : '';
    return `<div class="schedule-slot ${stateClass}">
      <span class="slot-icon">${slot.icon}</span>
      <div class="slot-info">
        <div class="slot-header">
          <span class="slot-label">${slot.label} ${currentBadge}</span>
          <span class="slot-amount">${slot.amount_ml}ml</span>
        </div>
        <span class="slot-time">${slot.time_range}</span>
      </div>
      <span class="slot-status">${stateIcon}</span>
    </div>`;
  }).join('');
}

async function saveWaterConfig() {
  if (!waterConfig) return;
  
  const cupSize = parseInt(document.getElementById("water-cup-general").value);
  const newConfig = {
    enabled: document.getElementById("water-enabled").checked,
    interval_minutes: parseInt(document.getElementById("water-interval").value),
    daily_goal_ml: waterConfig.daily_goal_ml,
    cup_size_ml: cupSize,
    sound_enabled: waterConfig.sound_enabled,
    start_hour: parseInt(document.getElementById("water-start-hour").value),
    end_hour: parseInt(document.getElementById("water-end-hour").value),
    stats: waterConfig.stats,
    schedule_enabled: currentWaterMode === "schedule",
  };
  
  savingWaterSettings = savingWaterSettings.then(async () => {
    try {
      await invoke("save_water_config", { newConfig });
      waterConfig = await invoke("get_water_config");
      await updateWaterStats();
    } catch (e) {
      console.error("Failed to save water config:", e);
      showFeedback("喝水设置未保存，请重试。", true);
    }
  });
  return savingWaterSettings;
}

async function saveWaterGoal() {
  if (!waterConfig || savingWaterGoal) return;
  const slider = document.getElementById("water-goal");
  const goalMl = Number(slider.value);
  const expectedGoalMl = waterGoalBase ?? waterConfig.daily_goal_ml;
  editingWaterGoal = true;
  savingWaterGoal = true;
  slider.disabled = true;
  savingWaterSettings = savingWaterSettings.then(async () => {
    try {
      waterConfig = await invoke("set_water_goal", { goalMl, expectedGoalMl });
      showFeedback(waterConfig.workbench_path ? "目标已保存，手机同步后会显示。" : "每日目标已保存。");
    } catch (error) {
      console.error("Failed to save water goal:", error);
      const reason = typeof error === "string" ? error.split("，恢复用待提交文件")[0] : "每日目标未保存，请重试。";
      showFeedback(reason, true);
      try { waterConfig = await invoke("get_water_config"); } catch { /* Keep the last confirmed goal. */ }
    } finally {
      editingWaterGoal = false;
      waterGoalRevision += 1;
      savingWaterGoal = false;
      waterGoalBase = undefined;
      slider.disabled = false;
      slider.value = waterConfig.daily_goal_ml;
      document.getElementById("water-goal-value").textContent = `${waterConfig.daily_goal_ml}ml`;
      await updateWaterStats();
    }
  });
  return savingWaterSettings;
}

async function previewWaterReminder() {
  const button = document.getElementById("water-preview-btn");
  button.disabled = true;
  try {
    await savingWaterSettings;
    await invoke("show_water_reminder");
    showFeedback("提醒已显示在屏幕右下角。确认喝水会记录一杯。");
  } catch (e) {
    console.error("Failed to preview water reminder:", e);
    showFeedback("提醒未能打开，请重试。", true);
  } finally {
    button.disabled = false;
  }
}

async function drinkWater() {
  const button = document.getElementById("drink-water-btn");
  button.disabled = true;
  let recorded = false;
  try {
    const status = await invoke("drink_one_cup");
    recorded = true;
    if (waterConfig) waterConfig.stats = {
      today_date: waterConfig.stats?.today_date,
      total_ml: status.total_ml,
      drink_count: status.drink_count,
      last_drink_time: status.last_drink_time,
      schedule_completed: status.schedule_slots ? 
        status.schedule_slots.map(s => s.completed) : 
        (waterConfig.stats?.schedule_completed || []),
    };
    await updateWaterStats();
    showFeedback(`已记录一杯，今天共 ${status.total_ml} ml。`);
  } catch (e) {
    console.error("Failed to record drink:", e);
    await updateWaterStats();
    showFeedback(recorded ? "饮水已经记录，界面更新失败，请重新打开 Mouban 查看。" : waterWriteErrorMessage(e), true);
  } finally {
    button.disabled = false;
  }
}

async function updateWaterStats() {
  const goalRevision = waterGoalRevision;
  try {
    const status = await invoke("get_water_status");
    
    document.getElementById("water-total").textContent = status.total_ml;
    document.getElementById("water-total-display").textContent = status.total_ml;
    
    // 更新 header
    if (status.schedule_enabled) {
      document.getElementById("header-water-info").textContent = 
        `💧 ${status.schedule_completed_count}/${status.schedule_total_slots}`;
    } else {
      document.getElementById("header-water-info").textContent = `💧 ${status.total_ml}ml`;
    }
    
    // 进度条
    const progressFill = document.getElementById("water-progress-fill");
    document.getElementById("water-progress-fill-interval").style.width = `${Math.min(100, status.progress_percent)}%`;
    if (status.schedule_enabled) {
      const percent = status.schedule_total_slots > 0 
        ? (status.schedule_completed_count / status.schedule_total_slots * 100) : 0;
      progressFill.style.width = `${percent}%`;
      document.getElementById("schedule-progress-text").textContent = 
        `${status.schedule_completed_count}/${status.schedule_total_slots} 时段`;
    } else {
      progressFill.style.width = `${status.progress_percent}%`;
    }
    
    // 渲染排班列表
    if (status.schedule_enabled && status.schedule_slots) {
      renderScheduleSlots(status.schedule_slots);
    }
    
    waterNextReminder = status.next_reminder_seconds || 0;
    const syncInfo = document.getElementById("water-sync-info");
    syncInfo.classList.toggle("hidden", !status.workbench_sync_enabled);
    if (status.workbench_sync_enabled) {
      syncInfo.textContent = status.workbench_sync_error || `已连接手机工作台 · ${(status.total_ml / 150).toLocaleString('zh-CN', { maximumFractionDigits: 2 })} / ${(status.daily_goal_ml / 150).toLocaleString('zh-CN', { maximumFractionDigits: 2 })} 杯，一杯按 150 ml 记录。目标可在电脑或手机调整。`;
    }
    if (!editingWaterGoal && goalRevision === waterGoalRevision) {
      if (waterConfig) waterConfig.daily_goal_ml = status.daily_goal_ml;
      document.getElementById("water-goal-display").textContent = status.daily_goal_ml;
      document.getElementById("water-goal-value").textContent = `${status.daily_goal_ml}ml`;
      document.getElementById("water-goal").value = status.daily_goal_ml;
    }
  } catch (e) {
    console.error("Failed to get water status:", e);
  }
}

function startWaterCountdown() {
  setInterval(() => {
    if (waterConfig && waterConfig.enabled && waterNextReminder > 0) {
      waterNextReminder--;
    }
  }, 1000);
}

async function setupWaterNotificationListener() {
  await listen("water-reminder", async () => {
    await updateWaterStats();
  });
  await listen("water-updated", async () => {
    await updateWaterStats();
  });
}

// ==================== 其他监听 ====================

async function setupNotificationListener() {
  await listen("trigger-notification", async () => {
    console.log("Notification triggered");
  });
}

async function setupFullscreenListener() {
  await listen("trigger-fullscreen", async (event) => {
    const payload = event.payload;
    try {
      await invoke("show_fullscreen", { 
        forced: payload.forced, 
        severity: payload.severity, 
        eyeHealth: payload.eye_health,
        skipHistoryJson: JSON.stringify(payload.skip_history || []),
        totalSkippedSeconds: payload.total_skipped_seconds || 0,
        aiTitle: payload.ai_title,
        aiMainText: payload.ai_main_text,
        aiSubText: payload.ai_sub_text,
        aiInteraction: payload.ai_interaction,
        sessionId: payload.session_id,
      });
    } catch (e) {
      console.error("Failed to show fullscreen:", e);
    }
  });
}

async function setupResumeListener() {
  await listen("show-settings", () => selectPage("settings"));
  await listen("system-resumed", (event) => {
    console.log("System resumed from sleep, gap:", event.payload);
  });
}

function selectPage(view) {
  document.querySelectorAll(".page-tab").forEach(tab => {
    const active = tab.dataset.view === view;
    tab.classList.toggle("active", active);
    tab.setAttribute("aria-pressed", String(active));
  });
  document.querySelectorAll("[data-page]").forEach(panel => {
    panel.classList.toggle("hidden", panel.dataset.page !== view);
  });
  window.scrollTo({ top: 0, behavior: "instant" });
}

// 全局函数：折叠区块
function toggleSection(id) {
  const content = document.getElementById(id);
  if (!content) return;
  const header = document.querySelector(`[aria-controls="${id}"]`);
  const expanded = content.classList.toggle("expanded");
  header.classList.toggle("expanded", expanded);
  header.setAttribute("aria-expanded", String(expanded));
}

// 使用事件委托统一处理折叠
document.addEventListener("DOMContentLoaded", () => {
  document.addEventListener("click", (e) => {
    const header = e.target.closest(".collapsible-header");
    if (header) {
      toggleSection(header.getAttribute("aria-controls"));
    }
  });
});
