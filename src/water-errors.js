export function waterWriteErrorMessage(error) {
  const reason = typeof error === "string" ? error.trim() : String(error?.message || "").trim();
  if (reason.includes("同步冲突")) {
    return "喝水记录有同步冲突，本次未记录。喝水设置中可查看原因。";
  }
  if (reason.includes("数据刚刚变化")) {
    return "手机工作台刚刚更新，本次未记录。稍等片刻再试。";
  }
  const detail = reason.split("本次尚未记录，恢复用待提交文件保留在")[0].trim();
  return detail ? detail.length > 72 ? `${detail.slice(0, 72)}…` : detail : "喝水记录未保存，请重试。";
}
