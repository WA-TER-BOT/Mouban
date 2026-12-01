// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
//! Adapter for the existing Workbench Markdown water habit. The shared file is
//! authoritative; a successful atomic rename is the only drinking commit point.
use chrono::{DateTime, Local, NaiveDate, SecondsFormat, Utc};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const ML_PER_CUP: u32 = 150;
const START: &str = "<!-- WB:DATA:START -->";
const END: &str = "<!-- WB:DATA:END -->";
static FILE_TRANSACTION: Mutex<()> = Mutex::new(());
static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq)]
pub struct WaterSyncSnapshot {
    pub cups: f64,
    pub target_cups: f64,
    pub total_ml: u32,
    pub goal_ml: u32,
    pub updated: Option<String>,
    pub record_id: Option<String>,
}

#[derive(Debug)]
struct Record {
    id: String,
    kind: String,
    updated: String,
    fields: BTreeMap<String, String>,
    parts: Vec<String>,
    content_start: usize,
    content_end: usize,
    duplicate_keys: bool,
}

impl Record {
    fn field(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }
    fn deleted(&self) -> bool {
        self.field("已删除") == "true"
    }
    fn water_definition(&self) -> bool {
        self.kind == "hdefs" && (self.field("习惯标识") == "water" || self.id == "hdefs-water")
    }
    fn water_record(&self) -> bool {
        self.kind == "hrecs"
            && (self.field("习惯标识") == "water" || self.field("记录标识").ends_with("#water"))
    }
    fn on_date(&self, date: &str) -> bool {
        self.water_record()
            && (self.field("日期").get(..10) == Some(date)
                || self.field("记录标识") == format!("{date}#water"))
    }
    fn validate(&self, date: Option<&str>) -> Result<(), String> {
        if self.id.is_empty() || self.duplicate_keys {
            return Err("手机喝水记录格式异常（标识为空或字段重复），请先在工作台检查。".into());
        }
        timestamp(&self.updated)?;
        if let Some(date) = date {
            if self.field("日期").get(..10) != Some(date)
                || (!self.field("习惯标识").is_empty() && self.field("习惯标识") != "water")
                || (!self.field("记录标识").is_empty()
                    && self.field("记录标识") != format!("{date}#water"))
            {
                return Err("手机喝水记录的日期与标识不一致，已暂停同步。".into());
            }
        }
        Ok(())
    }
    fn with_values(&self, updates: &[(&str, String)]) -> String {
        let mut parts = self.parts.clone();
        for (key, value) in updates {
            if let Some(part) = parts.iter_mut().find(|p| part_key(p) == *key) {
                let eq = part.find('=').expect("parsed field contains equals");
                part.truncate(eq + 1);
                part.push_str(&escape(value));
            } else {
                parts.push(format!(" {key}={}", escape(value)));
            }
        }
        parts.join(";")
    }
}

struct Document {
    records: Vec<Record>,
    end_marker_start: usize,
    newline: &'static str,
}

impl Document {
    fn parse(text: &str, require_markers: bool) -> Result<Self, String> {
        let mut lines = Vec::new();
        let mut offset = 0;
        for raw in text.split_inclusive('\n') {
            let line = raw.trim_end_matches('\n').trim_end_matches('\r');
            lines.push((offset, line));
            offset += raw.len();
        }
        let starts: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, (_, l))| l.trim() == START)
            .map(|(i, _)| i)
            .collect();
        let ends: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, (_, l))| l.trim() == END)
            .map(|(i, _)| i)
            .collect();
        let markers = starts.len() == 1 && ends.len() == 1 && starts[0] < ends[0];
        if require_markers && !markers {
            return Err("工作台数据区标记缺失或重复，已停止喝水写入以保护文件。".into());
        }
        let range = if markers {
            (starts[0] + 1, ends[0])
        } else {
            (0, lines.len())
        };
        let mut records = Vec::new();
        for (offset, line) in &lines[range.0..range.1] {
            if let Some(record) = parse_record(line, *offset) {
                records.push(record);
            }
        }
        Ok(Self {
            records,
            end_marker_start: if markers {
                lines[ends[0]].0
            } else {
                text.len()
            },
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
        })
    }
}

fn part_key(part: &str) -> &str {
    part.split_once('=')
        .map(|(key, _)| key.trim())
        .unwrap_or("")
}

fn split_parts(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            part.push(ch);
            if let Some(next) = chars.next() {
                part.push(next);
            }
        } else if ch == ';' {
            parts.push(part);
            part = String::new();
        } else {
            part.push(ch);
        }
    }
    parts.push(part);
    parts
}

fn unescape(raw: &str) -> String {
    let mut result = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            result.push(chars.next().unwrap_or(ch));
        } else {
            result.push(ch);
        }
    }
    result
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(['\r', '\n'], " ")
        .replace("-->", "-- >")
}

fn parse_record(line: &str, offset: usize) -> Option<Record> {
    let task = line.trim_start().strip_prefix('-')?.trim_start();
    if !(task.starts_with("[ ]") || task.starts_with("[x]") || task.starts_with("[X]")) {
        return None;
    }
    let opening = line.find("<!--")?;
    let comment = &line[opening + 4..];
    let whitespace = comment.len() - comment.trim_start().len();
    let content_start = opening + 4 + whitespace + 3;
    if !comment.trim_start().starts_with("wb:") {
        return None;
    }
    let closing = line.rfind("-->")?;
    if closing < content_start || !line[closing + 3..].trim().is_empty() {
        return None;
    }
    let content_end = content_start + line[content_start..closing].trim_end().len();
    let parts = split_parts(&line[content_start..content_end]);
    let mut all_fields = BTreeMap::new();
    let mut duplicate_keys = false;
    for part in &parts {
        if let Some((key, value)) = part.split_once('=') {
            if all_fields
                .insert(unescape(key.trim()), unescape(value))
                .is_some()
            {
                duplicate_keys = true;
            }
        }
    }
    let id = all_fields.remove("id").unwrap_or_default();
    let kind = all_fields.remove("kind").unwrap_or_default();
    let updated = all_fields.remove("updated").unwrap_or_default();
    Some(Record {
        id,
        kind,
        updated,
        fields: all_fields,
        parts,
        content_start: offset + content_start,
        content_end: offset + content_end,
        duplicate_keys,
    })
}

fn validate_date(date: &str) -> Result<(), String> {
    let parsed =
        NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| "喝水同步日期格式不正确。")?;
    if parsed.format("%Y-%m-%d").to_string() != date {
        return Err("喝水同步日期格式不正确。".into());
    }
    Ok(())
}

fn timestamp(value: &str) -> Result<i64, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.timestamp_millis())
        .map_err(|_| "手机喝水记录更新时间缺失或无效，已暂停同步。".into())
}

fn quantity(raw: &str, description: &str) -> Result<f64, String> {
    let n = raw
        .parse::<f64>()
        .map_err(|_| format!("手机{description}不是有效数字。"))?;
    if !n.is_finite() || n < 0.0 || n * f64::from(ML_PER_CUP) > f64::from(u32::MAX) {
        return Err(format!("手机{description}超出可同步范围。"));
    }
    Ok(n)
}

fn snapshot(document: &Document, date: &str) -> Result<WaterSyncSnapshot, String> {
    validate_date(date)?;
    let definitions: Vec<_> = document
        .records
        .iter()
        .filter(|r| r.water_definition() && !r.deleted())
        .collect();
    if definitions.len() != 1 {
        return Err(if definitions.is_empty() {
            "手机工作台的喝水习惯不存在或已删除，已暂停同步。"
        } else {
            "手机工作台存在多个喝水习惯定义，请先处理重复数据。"
        }
        .into());
    }
    let definition = definitions[0];
    definition.validate(None)?;
    if document
        .records
        .iter()
        .filter(|r| r.id == definition.id)
        .count()
        != 1
    {
        return Err("手机喝水习惯标识重复，请先处理数据冲突。".into());
    }
    if definition.field("单位") != "杯" || definition.field("打卡方式") != "计数" {
        return Err("手机喝水习惯须使用“计数 / 杯”，目前已暂停同步。".into());
    }
    let target_cups = quantity(definition.field("目标值"), "喝水目标")?;
    if target_cups == 0.0 {
        return Err("手机喝水目标须大于 0 杯，请先在工作台设置。".into());
    }
    let mut live = None;
    let mut last_deleted = None;
    for record in document.records.iter().filter(|r| r.on_date(date)) {
        record.validate(Some(date))?;
        if document
            .records
            .iter()
            .filter(|r| r.id == record.id)
            .count()
            != 1
        {
            return Err(format!(
                "{date} 存在多条有效喝水记录或重复标识，请先处理同步冲突。"
            ));
        }
        if record.deleted() {
            if last_deleted.map_or(true, |r: &Record| {
                timestamp(&record.updated).ok() > timestamp(&r.updated).ok()
            }) {
                last_deleted = Some(record);
            }
        } else if live.replace(record).is_some() {
            return Err(format!(
                "{date} 存在多条有效喝水记录，请先处理同步冲突；电脑不会合计或覆盖这些记录。"
            ));
        }
    }
    let cups = live
        .map(|r| quantity(r.field("完成数值"), "今日喝水数值"))
        .transpose()?
        .unwrap_or(0.0);
    Ok(WaterSyncSnapshot {
        cups,
        target_cups,
        total_ml: (cups * f64::from(ML_PER_CUP)).round() as u32,
        goal_ml: (target_cups * f64::from(ML_PER_CUP)).round() as u32,
        updated: live.or(last_deleted).map(|r| r.updated.clone()),
        record_id: live.map(|r| r.id.clone()),
    })
}

fn validate_conflict(
    document: &Document,
    text: &str,
    date: &str,
    name: &str,
) -> Result<(), String> {
    let conflict = Document::parse(text, false)?;
    for other in conflict
        .records
        .iter()
        .filter(|r| r.water_definition() || r.on_date(date))
    {
        other.validate(if other.water_record() {
            Some(date)
        } else {
            None
        })?;
        let existing: Vec<_> = document
            .records
            .iter()
            .filter(|r| r.id == other.id)
            .collect();
        if existing.len() == 1 {
            let current = existing[0];
            let older = timestamp(&other.updated)? < timestamp(&current.updated)?;
            let same = timestamp(&other.updated)? == timestamp(&current.updated)?
                && other.kind == current.kind
                && other.fields == current.fields;
            if older || same {
                continue;
            }
        } else if existing.is_empty() && other.deleted() {
            // A tombstone for an absent id cannot add a live water record.
            continue;
        }
        return Err(format!("喝水数据存在未处理的同步冲突（{name}），请先在工作台处理后重试；不会自动相加或取较大值。"));
    }
    Ok(())
}

fn conflict_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("工作台文件名无效。")?;
    let prefix = format!("{stem}.sync-conflict-");
    let mut files = Vec::new();
    for entry in fs::read_dir(parent).map_err(|e| format!("无法读取工作台同步目录：{e}"))?
    {
        let entry = entry.map_err(|e| format!("无法检查工作台同步冲突：{e}"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix)
            && name.ends_with(".md")
            && entry.file_type().map_err(|e| e.to_string())?.is_file()
        {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn check_conflicts(path: &Path, document: &Document, date: &str) -> Result<(), String> {
    for conflict in conflict_files(path)? {
        let text =
            fs::read_to_string(&conflict).map_err(|e| format!("无法读取工作台冲突副本：{e}"))?;
        let name = conflict.file_name().unwrap_or_default().to_string_lossy();
        validate_conflict(document, &text, date, &name)?;
    }
    Ok(())
}

fn load(path: &Path, date: &str) -> Result<(String, Document, WaterSyncSnapshot), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("无法读取手机工作台喝水数据：{e}"))?;
    let document = Document::parse(&text, true)?;
    let snapshot = snapshot(&document, date)?;
    check_conflicts(path, &document, date)?;
    Ok((text, document, snapshot))
}

pub fn read_snapshot(path: &Path, date: &str) -> Result<WaterSyncSnapshot, String> {
    let _guard = FILE_TRANSACTION
        .lock()
        .map_err(|_| "喝水同步正在恢复，请重新启动 Mouban。")?;
    load(path, date).map(|(_, _, snapshot)| snapshot)
}

fn next_updated(document: &Document, date: &str) -> Result<String, String> {
    let latest = document
        .records
        .iter()
        .filter(|r| r.on_date(date) || r.water_definition())
        .map(|r| timestamp(&r.updated))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .max();
    let next = latest
        .map(|t| t.checked_add(1).ok_or("手机喝水更新时间超出范围。"))
        .transpose()?
        .map_or(Local::now().timestamp_millis(), |t| {
            t.max(Local::now().timestamp_millis())
        });
    Ok(DateTime::<Utc>::from_timestamp_millis(next)
        .ok_or("无法生成喝水更新时间。")?
        .with_timezone(&Local)
        .to_rfc3339_opts(SecondsFormat::Millis, false))
}

fn plan_add(
    text: &str,
    document: &Document,
    current: &WaterSyncSnapshot,
    date: &str,
    ml: u32,
    updated: &str,
) -> Result<(String, WaterSyncSnapshot), String> {
    if ml == 0 {
        return Err("本次饮水量须大于 0 ml。".into());
    }
    timestamp(updated)?;
    let total_ml = current
        .total_ml
        .checked_add(ml)
        .ok_or("今日饮水量超出可同步范围。")?;
    let cups = f64::from(total_ml) / f64::from(ML_PER_CUP);
    // Six decimal places retain millilitre accuracy while staying in the phone's
    // decimal parser (which does not recognise scientific notation).
    let value = format!("{cups:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string();
    let done = cups >= current.target_cups;
    let record = current.record_id.as_ref().and_then(|id| {
        document
            .records
            .iter()
            .find(|r| &r.id == id && r.on_date(date) && !r.deleted())
    });
    let (new_text, id) = if let Some(record) = record {
        let body = record.with_values(&[
            ("updated", updated.into()),
            ("完成数值", value),
            ("是否完成", done.to_string()),
        ]);
        let mut result = text.to_string();
        result.replace_range(record.content_start..record.content_end, &body);
        (result, record.id.clone())
    } else {
        let base = format!("hrecs-eye-care-{date}-water");
        let mut id = base.clone();
        let mut suffix = 0;
        while document.records.iter().any(|r| r.id == id) {
            suffix += 1;
            id = format!("{base}-{}-{suffix}", timestamp(updated)?);
        }
        let line = format!("- [ ] hrecs {date}T00:00:00Z <!-- wb:id={id}; kind=hrecs; updated={updated}; 日期={date}T00:00:00Z; 习惯名称=喝水; 习惯标识=water; 记录标识={date}#water; 完成数值={value}; 是否完成={done} -->{}", document.newline);
        let mut result = text.to_string();
        result.insert_str(document.end_marker_start, &line);
        (result, id)
    };
    Ok((
        new_text,
        WaterSyncSnapshot {
            cups: value_as_number(cups),
            target_cups: current.target_cups,
            total_ml,
            goal_ml: current.goal_ml,
            updated: Some(updated.into()),
            record_id: Some(id),
        },
    ))
}

fn value_as_number(cups: f64) -> f64 {
    (cups * 1_000_000.0).round() / 1_000_000.0
}

pub fn add_ml(path: &Path, date: &str, ml: u32) -> Result<WaterSyncSnapshot, String> {
    let _guard = FILE_TRANSACTION
        .lock()
        .map_err(|_| "喝水同步正在恢复，请重新启动 Mouban。")?;
    let (original, document, current) = load(path, date)?;
    let updated = next_updated(&document, date)?;
    let (new_text, committed) = plan_add(&original, &document, &current, date, ml, &updated)?;
    commit(path, date, &original, &document, &new_text, "记录")?;
    Ok(committed)
}

fn plan_goal(
    text: &str,
    document: &Document,
    current: &WaterSyncSnapshot,
    goal_ml: u32,
    expected_goal_ml: u32,
    updated: &str,
) -> Result<(String, WaterSyncSnapshot), String> {
    if goal_ml == 0 {
        return Err("每日目标须大于 0 ml。".into());
    }
    if current.goal_ml == goal_ml {
        return Ok((text.to_string(), current.clone()));
    }
    if current.goal_ml != expected_goal_ml {
        return Err("手机喝水目标刚刚变化，本次未保存。请查看新目标后重新调整。".into());
    }
    timestamp(updated)?;
    let definition = document
        .records
        .iter()
        .find(|r| r.water_definition() && !r.deleted())
        .ok_or("手机喝水习惯不存在，目标未保存。")?;
    let target_cups = f64::from(goal_ml) / f64::from(ML_PER_CUP);
    let value = format!("{target_cups:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string();
    let body = definition.with_values(&[("updated", updated.into()), ("目标值", value)]);
    let mut result = text.to_string();
    result.replace_range(definition.content_start..definition.content_end, &body);
    let mut committed = current.clone();
    committed.goal_ml = goal_ml;
    committed.target_cups = value_as_number(target_cups);
    // Daily rows, including their drinking timestamps, remain byte-for-byte intact.
    Ok((result, committed))
}

pub fn set_goal_ml(
    path: &Path,
    date: &str,
    goal_ml: u32,
    expected_goal_ml: u32,
) -> Result<WaterSyncSnapshot, String> {
    let _guard = FILE_TRANSACTION
        .lock()
        .map_err(|_| "喝水同步正在恢复，请重新启动 Mouban。")?;
    let (original, document, current) = load(path, date)?;
    let updated = next_updated(&document, date)?;
    let (new_text, committed) = plan_goal(
        &original,
        &document,
        &current,
        goal_ml,
        expected_goal_ml,
        &updated,
    )?;
    if new_text != original {
        commit(path, date, &original, &document, &new_text, "保存")?;
    }
    Ok(committed)
}

fn commit(
    path: &Path,
    date: &str,
    original: &str,
    document: &Document,
    new_text: &str,
    action: &str,
) -> Result<(), String> {
    // Compare full content rather than only water fields, protecting unrelated
    // edits and Syncthing replacements occurring since the initial read.
    let unchanged = || -> Result<(), String> {
        if fs::read_to_string(path).map_err(|e| format!("无法检查工作台文件版本：{e}"))? != original
        {
            return Err(format!(
                "手机工作台数据刚刚变化，本次尚未{action}，请重新读取后重试。"
            ));
        }
        check_conflicts(path, &document, date)
    };
    unchanged()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let serial = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let staged = parent.join(format!(
        ".eye-care-water-{}-{serial}.pending",
        std::process::id()
    ));
    let pending_error = |e: String| {
        format!(
            "{e} 本次尚未{action}，恢复用待提交文件保留在 {}。",
            staged.display()
        )
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|e| format!("无法准备工作台喝水写入：{e}"))?;
    file.write_all(new_text.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| pending_error(format!("写入准备失败：{e}")))?;
    drop(file);
    unchanged().map_err(pending_error)?;
    // Rust's Windows rename uses MoveFileExW(REPLACE_EXISTING). The staging file
    // is on the same volume, so replacing the Markdown is the atomic commit.
    fs::rename(&staged, path).map_err(|e| pending_error(format!("工作台喝水数据保存失败：{e}")))?;
    // No fallible readback or cleanup after this point: callers must not retry a
    // drink that already committed. Subsequent polling observes remote changes.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const DATE: &str = "2026-10-02";
    const TIME: &str = "2026-10-02T23:40:00.001+08:00";
    fn row(id: &str, date: &str, cups: &str, updated: &str, deleted: bool) -> String {
        format!("- [ ] 喝水 <!-- wb:id={id}; kind=hrecs; updated={updated}; 日期={date}T00:00:00Z; 习惯名称=喝水; 习惯标识=water; 记录标识={date}#water; 完成数值={cups}; 是否完成=false; 自定义=a\\;b\\\\c{} -->", if deleted { "; 已删除=true" } else { "" })
    }
    fn fixture(rows: &str) -> String {
        format!("---\r\n原样: 保留\r\n---\r\n{START}\r\n- [ ] 水 <!-- wb:id=hdefs-water; kind=hdefs; updated=2026-09-26T18:03:28+08:00; 习惯标识=water; 目标值=8; 单位=杯; 打卡方式=计数 -->\r\n# 不相关的自由文本原样保留\r\n{rows}\r\n{END}\r\n尾部 原样\r\n")
    }
    fn view(text: &str) -> WaterSyncSnapshot {
        snapshot(&Document::parse(text, true).unwrap(), DATE).unwrap()
    }
    fn add(text: &str, ml: u32) -> (String, WaterSyncSnapshot) {
        let doc = Document::parse(text, true).unwrap();
        let current = snapshot(&doc, DATE).unwrap();
        plan_add(text, &doc, &current, DATE, ml, TIME).unwrap()
    }
    #[test]
    fn goal_edit_changes_only_definition_and_preserves_drinking_time_and_history() {
        let today = row("phone-today", DATE, "3", "2026-10-02T12:00:00+08:00", false);
        let yesterday = row("phone-yesterday", "2026-10-01", "8", TIME, false);
        let source = fixture(&format!("{today}\r\n{yesterday}"));
        let document = Document::parse(&source, true).unwrap();
        let current = snapshot(&document, DATE).unwrap();
        let (written, state) = plan_goal(&source, &document, &current, 1300, 1200, TIME).unwrap();
        let expected = source
            .replace(
                "updated=2026-09-26T18:03:28+08:00",
                &format!("updated={TIME}"),
            )
            .replace("目标值=8", "目标值=8.666667");
        assert_eq!(written, expected);
        assert_eq!(view(&written).goal_ml, 1300);
        assert_eq!(state.total_ml, 450);
        assert_eq!(state.updated, current.updated);
        assert_eq!(state.record_id, current.record_id);
    }
    #[test]
    fn goal_edit_without_daily_record_does_not_create_a_drink() {
        let source = fixture("");
        let document = Document::parse(&source, true).unwrap();
        let current = snapshot(&document, DATE).unwrap();
        let (written, state) = plan_goal(&source, &document, &current, 1500, 1200, TIME).unwrap();
        assert_eq!(view(&written).goal_ml, 1500);
        assert!(!written.contains("kind=hrecs"));
        assert_eq!(state.total_ml, 0);
        assert_eq!(state.updated, None);
    }
    #[test]
    fn stale_goal_edit_is_rejected_and_repeated_committed_goal_is_a_noop() {
        let source = fixture("").replace("目标值=8", "目标值=10");
        let document = Document::parse(&source, true).unwrap();
        let current = snapshot(&document, DATE).unwrap();
        assert!(plan_goal(&source, &document, &current, 1400, 1200, TIME)
            .unwrap_err()
            .contains("目标刚刚变化"));
        let (written, _) = plan_goal(&source, &document, &current, 1500, 1200, TIME).unwrap();
        assert_eq!(written, source);
        assert!(plan_goal(&source, &document, &current, 0, 1500, TIME).is_err());
    }
    #[test]
    fn definition_timestamp_advances_even_when_the_phone_clock_is_ahead() {
        let source = fixture("").replace("2026-09-26T18:03:28+08:00", "2099-01-01T00:00:00+08:00");
        let document = Document::parse(&source, true).unwrap();
        assert!(
            timestamp(&next_updated(&document, DATE).unwrap()).unwrap()
                > timestamp("2099-01-01T00:00:00+08:00").unwrap()
        );
    }
    #[test]
    fn no_record_is_read_only_and_first_drink_creates_one() {
        let source = fixture("");
        assert_eq!(view(&source).total_ml, 0);
        assert_eq!(view(&source).record_id, None);
        let (written, state) = add(&source, 150);
        assert_eq!(state.total_ml, 150);
        assert_eq!(
            state.record_id.as_deref(),
            Some("hrecs-eye-care-2026-10-02-water")
        );
        assert_eq!(view(&written), state);
        assert!(written.ends_with("尾部 原样\r\n"));
    }
    #[test]
    fn update_reuses_id_preserves_other_text_fields_and_newlines() {
        let source = fixture(&row(
            "phone-random",
            DATE,
            "3",
            "2026-10-02T12:00:00+08:00",
            false,
        ));
        let (written, state) = add(&source, 150);
        assert_eq!(state.total_ml, 600);
        assert_eq!(state.record_id.as_deref(), Some("phone-random"));
        let expected = source
            .replace(
                "updated=2026-10-02T12:00:00+08:00",
                &format!("updated={TIME}"),
            )
            .replace("完成数值=3", "完成数值=4");
        assert_eq!(written, expected);
        assert_eq!(view(&written), state);
    }
    #[test]
    fn imports_decreases_zero_and_fractional_values() {
        for (cups, ml) in [("3", 450), ("2", 300), ("0", 0), ("0.5", 75), ("1.5", 225)] {
            assert_eq!(
                view(&fixture(&row("phone", DATE, cups, TIME, false))).total_ml,
                ml
            );
        }
        let (written, state) = add(&fixture(&row("phone", DATE, "1.5", TIME, false)), 150);
        assert_eq!(state.cups, 2.5);
        assert_eq!(view(&written).total_ml, 375);
    }
    #[test]
    fn deletion_is_not_resurrected_by_import_or_new_drink() {
        let deleted = row("hrecs-eye-care-2026-10-02-water", DATE, "8", TIME, true);
        let source = fixture(&deleted);
        assert_eq!(view(&source).total_ml, 0);
        assert_eq!(view(&source).record_id, None);
        let (written, state) = add(&source, 150);
        assert!(written.contains(&deleted));
        assert_ne!(
            state.record_id.as_deref(),
            Some("hrecs-eye-care-2026-10-02-water")
        );
        assert_eq!(view(&written).total_ml, 150);
    }
    #[test]
    fn old_days_are_unchanged_and_goal_changes_are_respected() {
        let yesterday = row("phone-yesterday", "2026-10-01", "8", TIME, false);
        let source = fixture(&yesterday).replace("目标值=8", "目标值=10");
        assert_eq!(view(&source).total_ml, 0);
        assert_eq!(view(&source).goal_ml, 1500);
        let (written, _) = add(&source, 150);
        assert!(written.contains(&yesterday));
        let old_done = fixture(&row("phone", DATE, "8", TIME, false))
            .replace("是否完成=false", "是否完成=true")
            .replace("目标值=8", "目标值=10");
        assert_eq!(view(&old_done).total_ml, 1200);
        assert_eq!(view(&old_done).goal_ml, 1500);
        let (written, _) = add(&old_done, 150);
        assert!(written.contains("完成数值=9; 是否完成=false"));
    }
    #[test]
    fn duplicate_live_records_are_rejected_even_if_same_id() {
        let one = row("phone", DATE, "3", TIME, false);
        let two = row("other", DATE, "2", TIME, false);
        for second in [&one, &two] {
            let doc = Document::parse(&fixture(&format!("{one}\r\n{second}")), true).unwrap();
            assert!(snapshot(&doc, DATE).unwrap_err().contains("多条有效"));
        }
    }
    #[test]
    fn conflict_older_ignored_newer_different_and_equal_divergence_rejected() {
        let main = fixture(&row("phone", DATE, "3", TIME, false));
        let doc = Document::parse(&main, true).unwrap();
        let older = fixture(&row("phone", DATE, "9", "2026-10-02T10:00:00+08:00", false));
        assert!(validate_conflict(&doc, &older, DATE, "old.md").is_ok());
        assert!(validate_conflict(&doc, &main, DATE, "same.md").is_ok());
        for conflict in [
            fixture(&row("phone", DATE, "1", "2026-10-02T23:41:00+08:00", false)),
            fixture(&row("different", DATE, "3", TIME, false)),
            fixture(&row("phone", DATE, "2", TIME, false)),
        ] {
            assert!(validate_conflict(&doc, &conflict, DATE, "conflict.md")
                .unwrap_err()
                .contains("同步冲突"));
        }
        assert!(validate_conflict(&doc, "与水无关的自由文本\n", DATE, "irrelevant.md").is_ok());
    }
    #[test]
    fn goal_reached_and_non_cup_amount_round_trip() {
        let (written, state) = add(&fixture(&row("phone", DATE, "7", TIME, false)), 150);
        assert_eq!(state.total_ml, 1200);
        assert!(written.contains("完成数值=8; 是否完成=true"));
        let (written, state) = add(&fixture(""), 100);
        assert_eq!(view(&written).total_ml, 100);
        assert_eq!(state.cups, 0.666667);
    }
    #[test]
    fn escaped_fields_parse_and_invalid_numbers_units_markers_reject() {
        let source = fixture(&row("phone", DATE, "1", TIME, false));
        let doc = Document::parse(&source, true).unwrap();
        assert_eq!(doc.records[1].field("自定义"), "a;b\\c");
        assert!(Document::parse("没有数据区", true).is_err());
        for altered in [
            source.replace("完成数值=1", "完成数值=NaN"),
            source.replace("单位=杯", "单位=ml"),
            source.replace("目标值=8", "目标值=0"),
            source.replace("记录标识=2026-10-02#water", "记录标识=2026-10-01#water"),
        ] {
            assert!(snapshot(&Document::parse(&altered, true).unwrap(), DATE).is_err());
        }
    }
}
