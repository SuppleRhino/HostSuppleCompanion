use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

pub const SNAPSHOT_SCHEMA: u64 = 1;

pub fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn number_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    }
}

fn progress_from_items(items: Option<&Value>) -> Option<Value> {
    let items = items?.as_array()?;
    let done = items
        .iter()
        .filter(|item| item.get("done").and_then(Value::as_bool) == Some(true))
        .count();
    Some(json!({ "done": done, "total": items.len() }))
}

fn derive_character(chr: &Value) -> Value {
    let status = if text_field(chr, "status").as_deref() == Some("created") {
        "created"
    } else {
        "planned"
    };
    let created = status == "created";
    let level = if created {
        number_i64(chr.get("level")).map(|n| n.clamp(1, 60))
    } else {
        None
    };

    let professions: Vec<Value> = chr
        .get("professions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut profession_skills = Map::new();
    if let Some(skills) = chr.get("profSkill").and_then(Value::as_object) {
        for (profession, raw) in skills {
            if profession.trim().is_empty() {
                continue;
            }
            if let Some(rank) = number_i64(Some(raw)) {
                profession_skills.insert(profession.clone(), json!(rank.clamp(0, 300)));
            }
        }
    }

    let available = if created {
        level.map(|l| (l - 9).max(0)).unwrap_or(0)
    } else {
        0
    };
    let mut spent = 0i64;
    let mut has_nodes = false;
    if let Some(nodes) = chr.get("talentNodes").and_then(Value::as_array) {
        if !nodes.is_empty() {
            has_nodes = true;
        }
        for node in nodes {
            if let Some(rank) = number_i64(node.get("rank")) {
                if rank > 0 {
                    spent += rank;
                }
            }
        }
    }
    if !has_nodes {
        if let Some(trees) = chr.get("talents").and_then(Value::as_object) {
            for allocations in trees.values() {
                if let Some(allocations) = allocations.as_object() {
                    for rank in allocations.values() {
                        if let Some(rank) = number_i64(Some(rank)) {
                            if rank > 0 {
                                spent += rank;
                            }
                        }
                    }
                }
            }
        }
    }
    let planned = chr
        .get("talentPlan")
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);

    let checklist = progress_from_items(chr.get("checklist"));
    let crafting = progress_from_items(chr.get("crafting").and_then(|c| c.get("items")));
    let currency = chr.get("currency").and_then(Value::as_object).map(|c| {
        json!({
            "gold": number_i64(c.get("gold")).unwrap_or(0).max(0),
            "silver": number_i64(c.get("silver")).unwrap_or(0).max(0),
            "copper": number_i64(c.get("copper")).unwrap_or(0).max(0),
        })
    });
    let realm = chr
        .get("armory")
        .and_then(|a| text_field(a, "realm"))
        .or_else(|| text_field(chr, "realm"));
    let class = text_field(chr, "cls").or_else(|| text_field(chr, "class"));
    let last_updated = text_field(chr, "updatedAt").or_else(|| text_field(chr, "savedAt"));

    let mut out = Map::new();
    out.insert("id".into(), json!(text_field(chr, "id").unwrap_or_default()));
    out.insert("name".into(), json!(text_field(chr, "name").unwrap_or_default()));
    out.insert("realm".into(), json!(realm));
    out.insert("faction".into(), json!(text_field(chr, "faction").unwrap_or_default()));
    out.insert("race".into(), json!(text_field(chr, "race").unwrap_or_default()));
    out.insert("class".into(), json!(class.unwrap_or_default()));
    out.insert("role".into(), json!(text_field(chr, "role").unwrap_or_default()));
    out.insert("status".into(), json!(status));
    out.insert("level".into(), json!(level));
    out.insert("professions".into(), Value::Array(professions));
    out.insert("professionSkill".into(), Value::Object(profession_skills));
    out.insert(
        "talentPoints".into(),
        json!({ "available": available, "spent": spent, "planned": planned }),
    );
    out.insert("checklist".into(), checklist.unwrap_or(Value::Null));
    out.insert("crafting".into(), crafting.unwrap_or(Value::Null));
    out.insert("currency".into(), currency.unwrap_or(Value::Null));
    out.insert("lastUpdatedAt".into(), json!(last_updated));
    Value::Object(out)
}

pub fn build_snapshot(
    document: Option<&Value>,
    revision: u64,
    reason: &str,
    changed: bool,
    captured_at: DateTime<Utc>,
) -> Value {
    let characters_src: Vec<&Value> = document
        .and_then(|doc| doc.get("characters"))
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();

    let mut characters = Vec::with_capacity(characters_src.len());
    let mut created = 0u64;
    let mut planned = 0u64;
    let mut faction_counts: BTreeMap<&'static str, u64> = BTreeMap::new();
    for key in ["alliance", "horde", "skyborne", "unknown"] {
        faction_counts.insert(key, 0);
    }
    let mut class_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut max_level: Option<i64> = None;
    let mut total_levels = 0i64;

    for chr in characters_src {
        let item = derive_character(chr);
        if item["status"] == "created" {
            created += 1;
            if let Some(level) = item["level"].as_i64() {
                max_level = Some(max_level.map_or(level, |m| m.max(level)));
                total_levels += level;
            }
        } else {
            planned += 1;
        }
        let faction = item["faction"].as_str().unwrap_or("");
        let key = match faction {
            "alliance" => "alliance",
            "horde" => "horde",
            "skyborne" => "skyborne",
            _ => "unknown",
        };
        *faction_counts.entry(key).or_insert(0) += 1;
        let class = item["class"].as_str().filter(|s| !s.is_empty()).unwrap_or("unknown");
        *class_counts.entry(class.to_string()).or_insert(0) += 1;
        characters.push(item);
    }

    let total = characters.len() as u64;
    json!({
        "schema": SNAPSHOT_SCHEMA,
        "capturedAt": iso(captured_at),
        "reason": reason,
        "changed": changed,
        "revision": revision,
        "roster": {
            "characters": total,
            "created": created,
            "planned": planned,
            "byFaction": faction_counts,
            "byClass": class_counts,
            "maxLevel": max_level,
            "totalLevels": total_levels,
        },
        "characters": characters,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastSnapshot {
    pub captured_at: DateTime<Utc>,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct CapturePolicy {
    pub change_interval_minutes: u64,
    pub heartbeat_hours: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureDecision {
    pub reason: &'static str,
    pub changed: bool,
}

pub fn decide_capture(
    store_revision: u64,
    document_present: bool,
    last: Option<&LastSnapshot>,
    now: DateTime<Utc>,
    policy: &CapturePolicy,
    startup: bool,
) -> Option<CaptureDecision> {
    let Some(last) = last else {
        let changed = document_present || store_revision > 0;
        return Some(CaptureDecision { reason: "startup", changed });
    };
    let elapsed = (now - last.captured_at).to_std().unwrap_or(Duration::ZERO);
    let change_due = Duration::from_secs(policy.change_interval_minutes.saturating_mul(60));
    let heartbeat_due = Duration::from_secs(policy.heartbeat_hours.saturating_mul(3600));
    let changed = store_revision != last.revision;

    // First real data after an empty startup snapshot must not wait an hour.
    if changed && last.revision == 0 && store_revision > 0 {
        return Some(CaptureDecision {
            reason: if startup { "startup" } else { "change" },
            changed: true,
        });
    }
    if startup {
        if changed || elapsed >= heartbeat_due {
            return Some(CaptureDecision { reason: "startup", changed });
        }
        return None;
    }
    if elapsed >= heartbeat_due {
        return Some(CaptureDecision { reason: "heartbeat", changed });
    }
    if changed && elapsed >= change_due {
        return Some(CaptureDecision { reason: "change", changed: true });
    }
    None
}

pub fn parse_last_snapshot(value: &Value) -> Option<LastSnapshot> {
    let captured_at = value
        .get("capturedAt")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())?
        .with_timezone(&Utc);
    let revision = value.get("revision").and_then(Value::as_u64).unwrap_or(0);
    Some(LastSnapshot { captured_at, revision })
}

pub fn months_dir(dir: &Path) -> PathBuf {
    dir.join("months")
}

pub fn month_key(snapshot: &Value) -> Option<String> {
    let captured = snapshot.get("capturedAt")?.as_str()?;
    if captured.len() < 7 {
        return None;
    }
    let key = &captured[..7];
    let bytes = key.as_bytes();
    if bytes[4] == b'-' && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[5..].iter().all(u8::is_ascii_digit) {
        Some(key.to_string())
    } else {
        None
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Path {} has no file name.", path.display()))?;
    let temp_path = path.with_file_name(format!("{file_name}.{}.tmp", std::process::id()));
    let mut file = File::create(&temp_path).map_err(|e| format!("Could not create {}: {e}", temp_path.display()))?;
    if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Could not write {}: {err}", temp_path.display()));
    }
    drop(file);
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Could not replace {}: {err}", path.display()));
    }
    Ok(())
}

fn read_json_array(path: &Path) -> Result<Vec<Value>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))?
            .as_array()
            .cloned()
            .ok_or_else(|| format!("{} does not contain a JSON array.", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
}

pub fn read_latest(dir: &Path) -> Option<Value> {
    let text = fs::read_to_string(dir.join("latest.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_month(dir: &Path, month: &str) -> Result<Option<Value>, String> {
    let bytes = month.as_bytes();
    let valid = bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..].iter().all(u8::is_ascii_digit);
    if !valid {
        return Ok(None);
    }
    let path = months_dir(dir).join(format!("{month}.json"));
    match fs::read_to_string(&path) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text)
                .map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))?;
            Ok(Some(value))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("Could not read {}: {err}", path.display())),
    }
}

fn rebuild_index(dir: &Path) -> Value {
    let mut months: Vec<Value> = Vec::new();
    let mut total = 0u64;
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;
    if let Ok(entries) = fs::read_dir(months_dir(dir)) {
        let mut files: Vec<(String, PathBuf)> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let month = name.strip_suffix(".json")?.to_string();
                Some((month, entry.path()))
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (month, path) in files {
            let Ok(items) = read_json_array(&path) else {
                continue;
            };
            let count = items.len() as u64;
            if count == 0 {
                continue;
            }
            let first_at = items
                .first()
                .and_then(|s| s.get("capturedAt"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let last_at = items
                .last()
                .and_then(|s| s.get("capturedAt"))
                .and_then(Value::as_str)
                .map(str::to_string);
            total += count;
            if first.is_none() {
                first = first_at.clone();
            }
            if last_at.is_some() {
                last = last_at.clone();
            }
            months.push(json!({
                "month": month,
                "count": count,
                "file": format!("months/{month}.json"),
                "firstCapturedAt": first_at,
                "lastCapturedAt": last_at,
            }));
        }
    }
    json!({
        "schema": SNAPSHOT_SCHEMA,
        "firstCapturedAt": first,
        "lastCapturedAt": last,
        "snapshotCount": total,
        "months": months,
    })
}

pub fn read_index(dir: &Path) -> Value {
    match fs::read_to_string(dir.join("index.json")) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.get("months").and_then(Value::as_array).is_some() => value,
            _ => rebuild_index(dir),
        },
        Err(_) => rebuild_index(dir),
    }
}

pub fn write_snapshot(dir: &Path, snapshot: &Value) -> Result<PathBuf, String> {
    let month = month_key(snapshot).ok_or_else(|| "Snapshot has no valid capturedAt month.".to_string())?;
    let months = months_dir(dir);
    fs::create_dir_all(&months).map_err(|e| format!("Could not create {}: {e}", months.display()))?;
    let month_path = months.join(format!("{month}.json"));

    let mut items = read_json_array(&month_path)?;
    items.push(snapshot.clone());
    let month_bytes = serde_json::to_vec_pretty(&items).map_err(|e| e.to_string())?;
    write_atomic(&month_path, &month_bytes)?;

    let latest_bytes = serde_json::to_vec_pretty(snapshot).map_err(|e| e.to_string())?;
    write_atomic(&dir.join("latest.json"), &latest_bytes)?;

    let mut index = read_index(dir);
    let entry = json!({
        "month": month,
        "count": items.len(),
        "file": format!("months/{month}.json"),
        "firstCapturedAt": items.first().and_then(|s| s.get("capturedAt")).cloned().unwrap_or(Value::Null),
        "lastCapturedAt": items.last().and_then(|s| s.get("capturedAt")).cloned().unwrap_or(Value::Null),
    });
    let mut months_list: Vec<Value> = index
        .get("months")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.get("month").and_then(Value::as_str) != Some(month.as_str()))
        .collect();
    months_list.push(entry);
    months_list.sort_by(|a, b| {
        a.get("month")
            .and_then(Value::as_str)
            .cmp(&b.get("month").and_then(Value::as_str))
    });
    let total: u64 = months_list
        .iter()
        .filter_map(|m| m.get("count").and_then(Value::as_u64))
        .sum();
    let first_at = months_list
        .first()
        .and_then(|m| m.get("firstCapturedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    let last_at = months_list
        .iter()
        .rev()
        .find_map(|m| m.get("lastCapturedAt").filter(|v| !v.is_null()).cloned())
        .unwrap_or(Value::Null);
    index = json!({
        "schema": SNAPSHOT_SCHEMA,
        "firstCapturedAt": first_at,
        "lastCapturedAt": last_at,
        "snapshotCount": total,
        "months": months_list,
    });
    let index_bytes = serde_json::to_vec_pretty(&index).map_err(|e| e.to_string())?;
    write_atomic(&dir.join("index.json"), &index_bytes)?;
    Ok(month_path)
}

pub struct CaptureLock {
    path: PathBuf,
}

impl Drop for CaptureLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn acquire_lock(dir: &Path) -> Result<CaptureLock, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let path = dir.join(".capture.lock");
    for _ in 0..20 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                return Ok(CaptureLock { path });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .map(|age| age > Duration::from_secs(60))
                    .unwrap_or(false);
                if stale {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(format!("Could not create {}: {err}", path.display())),
        }
    }
    Err("History capture is busy; try again.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 29, 12, 0, 0).unwrap()
    }

    fn doc() -> Value {
        json!({
            "schema": 1,
            "tombstones": [],
            "characters": [
                {
                    "id": "chr_1",
                    "name": "Supple Rhino",
                    "faction": "alliance",
                    "race": "human",
                    "cls": "warrior",
                    "role": "tank",
                    "status": "created",
                    "level": 60,
                    "professions": ["mining", "blacksmithing"],
                    "profSkill": { "mining": 300, "blacksmithing": 285, "engineering": 999 },
                    "talentNodes": [
                        { "name": "A", "rank": 5, "maxRank": 5 },
                        { "name": "B", "rank": 3, "maxRank": 3 },
                        { "name": "C", "rank": 0, "maxRank": 1 }
                    ],
                    "talentPlan": ["x", "y", "z"],
                    "checklist": [ { "id": "a", "done": true }, { "id": "b", "done": false }, { "id": "c", "done": true } ],
                    "crafting": { "items": [ { "id": "i1", "done": true }, { "id": "i2", "done": false } ] },
                    "currency": { "gold": 123, "silver": 45, "copper": 67 },
                    "armory": { "realm": "Normal" },
                    "updatedAt": "2026-12-28T21:14:00.000Z"
                },
                {
                    "id": "chr_2",
                    "name": "Testplan",
                    "faction": "horde",
                    "race": "orc",
                    "cls": "shaman",
                    "status": "planned",
                    "level": 60,
                    "profSkill": { "mining": 50 },
                    "talentNodes": [ { "name": "X", "rank": 4 } ],
                    "talents": { "Elemental": { "Old": 2 } },
                    "talentPlan": ["a", "b"],
                    "checklist": [],
                    "currency": { "gold": 5 }
                },
                {
                    "id": "chr_3",
                    "name": "Oldlegacy",
                    "faction": "skyborne",
                    "race": "skyborne",
                    "class": "mage",
                    "status": "created",
                    "level": 99,
                    "talents": { "Arcane": { "A": 2, "B": 3 }, "Fire": { "C": 1 } }
                },
                {
                    "id": "chr_4",
                    "name": "Mystery",
                    "faction": "pirates",
                    "status": "planned"
                }
            ]
        })
    }

    #[test]
    fn snapshot_derives_all_fields() {
        let snap = build_snapshot(Some(&doc()), 42, "change", true, fixed_now());
        assert_eq!(snap["schema"], 1);
        assert_eq!(snap["capturedAt"], "2026-12-29T12:00:00Z");
        assert_eq!(snap["revision"], 42);
        assert_eq!(snap["roster"]["characters"], 4);
        assert_eq!(snap["roster"]["created"], 2);
        assert_eq!(snap["roster"]["planned"], 2);
        assert_eq!(snap["roster"]["byFaction"]["alliance"], 1);
        assert_eq!(snap["roster"]["byFaction"]["horde"], 1);
        assert_eq!(snap["roster"]["byFaction"]["skyborne"], 1);
        assert_eq!(snap["roster"]["byFaction"]["unknown"], 1);
        assert_eq!(snap["roster"]["byClass"]["warrior"], 1);
        assert_eq!(snap["roster"]["byClass"]["shaman"], 1);
        assert_eq!(snap["roster"]["byClass"]["mage"], 1);
        assert_eq!(snap["roster"]["byClass"]["unknown"], 1);
        assert_eq!(snap["roster"]["maxLevel"], 60);
        assert_eq!(snap["roster"]["totalLevels"], 120);

        let c1 = &snap["characters"][0];
        assert_eq!(c1["name"], "Supple Rhino");
        assert_eq!(c1["class"], "warrior");
        assert_eq!(c1["level"], 60);
        assert_eq!(c1["professionSkill"]["mining"], 300);
        assert_eq!(c1["professionSkill"]["blacksmithing"], 285);
        assert_eq!(c1["professionSkill"]["engineering"], 300);
        assert_eq!(c1["talentPoints"], json!({ "available": 51, "spent": 8, "planned": 3 }));
        assert_eq!(c1["checklist"], json!({ "done": 2, "total": 3 }));
        assert_eq!(c1["crafting"], json!({ "done": 1, "total": 2 }));
        assert_eq!(c1["currency"], json!({ "gold": 123, "silver": 45, "copper": 67 }));
        assert_eq!(c1["realm"], "Normal");
        assert_eq!(c1["lastUpdatedAt"], "2026-12-28T21:14:00.000Z");

        let planned = &snap["characters"][1];
        assert_eq!(planned["status"], "planned");
        assert_eq!(planned["level"], Value::Null);
        assert_eq!(planned["talentPoints"], json!({ "available": 0, "spent": 4, "planned": 2 }));
        assert_eq!(planned["checklist"], json!({ "done": 0, "total": 0 }));
        assert_eq!(planned["crafting"], Value::Null);
        assert_eq!(planned["currency"], json!({ "gold": 5, "silver": 0, "copper": 0 }));

        let legacy = &snap["characters"][2];
        assert_eq!(legacy["level"], 60);
        assert_eq!(legacy["class"], "mage");
        assert_eq!(legacy["talentPoints"], json!({ "available": 51, "spent": 6, "planned": 0 }));
        assert_eq!(legacy["checklist"], Value::Null);

        let mystery = &snap["characters"][3];
        assert_eq!(mystery["faction"], "pirates");
        assert_eq!(mystery["level"], Value::Null);
    }

    #[test]
    fn snapshot_without_document_is_empty() {
        let snap = build_snapshot(None, 0, "startup", false, fixed_now());
        assert_eq!(snap["roster"]["characters"], 0);
        assert_eq!(snap["roster"]["maxLevel"], Value::Null);
        assert_eq!(snap["characters"], json!([]));
    }

    #[test]
    fn capture_policy_rules() {
        let policy = CapturePolicy { change_interval_minutes: 60, heartbeat_hours: 12 };
        let now = fixed_now();
        let last = LastSnapshot { captured_at: now - chrono::Duration::minutes(30), revision: 5 };

        // No snapshot yet: always capture on startup.
        let first = decide_capture(0, false, None, now, &policy, true).unwrap();
        assert_eq!(first.reason, "startup");
        assert!(!first.changed);

        // Changed within the hour after startup: wait.
        assert!(decide_capture(6, true, Some(&last), now, &policy, false).is_none());
        // Startup with changed revision: capture immediately even within the hour.
        let catchup = decide_capture(6, true, Some(&last), now, &policy, true).unwrap();
        assert_eq!(catchup.reason, "startup");
        assert!(catchup.changed);

        // Unchanged startup within the hour: nothing.
        assert!(decide_capture(5, true, Some(&last), now, &policy, true).is_none());

        // Changed and an hour elapsed: change.
        let last_hour = LastSnapshot { captured_at: now - chrono::Duration::minutes(60), revision: 5 };
        let change = decide_capture(6, true, Some(&last_hour), now, &policy, false).unwrap();
        assert_eq!(change.reason, "change");
        assert!(change.changed);

        // Heartbeat: 12h elapsed, even unchanged.
        let last_half = LastSnapshot { captured_at: now - chrono::Duration::hours(12), revision: 5 };
        let beat = decide_capture(5, true, Some(&last_half), now, &policy, false).unwrap();
        assert_eq!(beat.reason, "heartbeat");
        assert!(!beat.changed);
        let beat_changed = decide_capture(9, true, Some(&last_half), now, &policy, false).unwrap();
        assert_eq!(beat_changed.reason, "heartbeat");
        assert!(beat_changed.changed);

        // Heartbeat overdue on startup with no change: capture.
        let last_overdue = LastSnapshot { captured_at: now - chrono::Duration::hours(13), revision: 5 };
        let startup_late = decide_capture(5, true, Some(&last_overdue), now, &policy, true).unwrap();
        assert_eq!(startup_late.reason, "startup");
        assert!(!startup_late.changed);

        // First real save after an empty (revision 0) startup snapshot is captured immediately.
        let empty_last = LastSnapshot { captured_at: now - chrono::Duration::minutes(5), revision: 0 };
        let first_data = decide_capture(1, true, Some(&empty_last), now, &policy, false).unwrap();
        assert_eq!(first_data.reason, "change");
        assert!(first_data.changed);
        assert!(decide_capture(0, false, Some(&empty_last), now, &policy, false).is_none());
    }

    #[test]
    fn history_files_round_trip_across_months() {
        let dir = std::env::temp_dir().join(format!("supple-history-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dec = build_snapshot(Some(&doc()), 1, "startup", true, Utc.with_ymd_and_hms(2026, 12, 31, 23, 0, 0).unwrap());
        let jan = build_snapshot(Some(&doc()), 2, "heartbeat", false, Utc.with_ymd_and_hms(2027, 1, 1, 11, 0, 0).unwrap());
        write_snapshot(&dir, &dec).unwrap();
        write_snapshot(&dir, &jan).unwrap();

        let dec_month = read_month(&dir, "2026-12").unwrap().unwrap();
        let jan_month = read_month(&dir, "2027-01").unwrap().unwrap();
        assert_eq!(dec_month.as_array().unwrap().len(), 1);
        assert_eq!(jan_month.as_array().unwrap().len(), 1);
        assert!(read_month(&dir, "2027-02").unwrap().is_none());
        assert!(read_month(&dir, "../evil").unwrap().is_none());

        let latest = read_latest(&dir).unwrap();
        assert_eq!(latest["revision"], 2);
        assert_eq!(parse_last_snapshot(&latest).unwrap().revision, 2);

        let index = read_index(&dir);
        assert_eq!(index["snapshotCount"], 2);
        assert_eq!(index["firstCapturedAt"], "2026-12-31T23:00:00Z");
        assert_eq!(index["lastCapturedAt"], "2027-01-01T11:00:00Z");
        assert_eq!(index["months"].as_array().unwrap().len(), 2);
        assert_eq!(index["months"][0]["file"], "months/2026-12.json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_lock_is_exclusive() {
        let dir = std::env::temp_dir().join(format!("supple-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = acquire_lock(&dir).unwrap();
        assert!(acquire_lock(&dir).is_err());
        drop(first);
        assert!(acquire_lock(&dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
