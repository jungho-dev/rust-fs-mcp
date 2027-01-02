//! batch.rs
//! core::call::batch
//!
//! Shared batch runner that executes items[] inputs per-item.
//! Handles sequential, pooled-parallel, and mutation-safe execution plus the
//! succeededCount / failedCount / totalCount response shape.
//! Parallel batches run on a lazy persistent worker pool with an atomic work cursor;
//! the caller thread always participates, so no OS thread is spawned per request.
//!

use crate::core::cancel::{current_cancel_flag, enter_cancel_scope};
use crate::core::client::current_client_host;
use crate::core::config::canonical_key;
use crate::core::response::{
    ITEM_OVERHEAD_BYTES, RawResult, TruncateScope, compact_enabled, content_bytes,
    drop_text_fields, effective_compress, enforce_payload_budget, error_text_copies,
    host_output_bytes, structured_bytes, text_content, whole_reply_budget, wire_len,
    wire_prefix_end,
};
use crate::core::settings::CompressMode;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::fmt::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

pub struct BatchItem {
    pub index: usize,
    pub summary: String,
    // Compact responses never retain a verbatim request echo.
    pub input: Option<Value>,
    pub result: RawResult,
}
// 0. Batch plans (ported from go-fs-mcp) ---------------------------------------------------
// Below min_parallel a batch runs inline on the caller thread; at or above it, up to
// max_workers-1 pool workers join the caller on the shared cursor.
#[derive(Clone, Copy)]
pub struct BatchPlan {
    pub min_parallel: usize,
    pub max_workers: usize,
}
pub const READ_PLAN: BatchPlan = BatchPlan {
    min_parallel: 3,
    max_workers: 8,
};
pub const STAT_PLAN: BatchPlan = BatchPlan {
    min_parallel: 4,
    max_workers: 16,
};
pub const SEARCH_PLAN: BatchPlan = BatchPlan {
    min_parallel: 2,
    max_workers: 2,
};
pub const FETCH_PLAN: BatchPlan = BatchPlan {
    min_parallel: 2,
    max_workers: 32,
};
pub const DOWNLOAD_PLAN: BatchPlan = BatchPlan {
    min_parallel: 2,
    max_workers: 16,
};
const MUTATION_PLAN: BatchPlan = BatchPlan {
    min_parallel: 2,
    max_workers: 4,
};
// 독립성 판정이 O(n²)이므로 병렬 mutation은 이 개수까지만 시도한다(go maxMutationFanout).
const MAX_MUTATION_FANOUT: usize = 256;

pub fn parallel_plan() -> BatchPlan {
    BatchPlan {
        min_parallel: 2,
        max_workers: available_parallelism(),
    }
}
pub fn available_parallelism() -> usize {
    thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4)
}
// 1. Run batch ----------------------------------------------------------------------------
// Handlers pass borrowed items; the per-item Value clone only happens in full mode for the
// input echo, so large write/edit bodies are no longer copied twice on the hot path.
pub fn run_batch<F>(items: &[Value], mut run_item: F) -> Vec<BatchItem>
where
    F: FnMut(&Value) -> RawResult,
{
    let keep_input = !compact_enabled();
    items
        .iter()
        .enumerate()
        .map(|(index, item)| BatchItem {
            index: index + 1,
            summary: summarize_input(item),
            input: keep_input.then(|| item.clone()),
            result: run_item(item),
        })
        .collect()
}
pub fn run_batch_parallel<F>(items: &[Value], plan: BatchPlan, run_item: F) -> Vec<BatchItem>
where
    F: Fn(&Value) -> RawResult + Send + Sync + 'static,
{
    let total = items.len();
    let workers = adaptive_workers(total, plan);
    if workers <= 1 {
        return run_batch(items, run_item);
    }
    // Pool workers need 'static data: clone the (small) item objects into an Arc once.
    // Pool-eligible tools carry path-sized items, so this clone is nanoseconds versus the
    // per-request OS-thread spawns it replaces.
    let shared_items: Arc<Vec<Value>> = Arc::new(items.to_vec());
    let slots: Arc<Vec<Mutex<Option<RawResult>>>> =
        Arc::new((0..total).map(|_| Mutex::new(None)).collect());
    let job_items = Arc::clone(&shared_items);
    let job_slots = Arc::clone(&slots);
    // 풀 워커가 요청 취소 플래그를 보도록 호출 스레드의 범위를 항목마다 넘긴다.
    let cancel_flag = current_cancel_flag();
    pool_execute(total, workers - 1, move |index| {
        let _scope = enter_cancel_scope(cancel_flag.clone());
        let result = run_item(&job_items[index]);
        *job_slots[index].lock().unwrap() = Some(result);
    });

    let keep_input = !compact_enabled();
    items
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let result = slots[index]
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| RawResult::error("batch worker panicked"));
            BatchItem {
                index: index + 1,
                summary: summarize_input(input),
                input: keep_input.then(|| input.clone()),
                result,
            }
        })
        .collect()
}
// 1a. Mutation batch ------------------------------------------------------------------------
// Filesystem mutations only run in parallel when every item touches provably independent
// paths: same path, ancestor/descendant, unknown shape, or over-fanout all fall back to the
// sequential runner, preserving the original ordering semantics (go RunBatchMutation).
pub fn run_batch_mutation<F, T>(items: &[Value], touched: T, run_item: F) -> Vec<BatchItem>
where
    F: Fn(&Value) -> RawResult + Send + Sync + 'static,
    T: Fn(&Value) -> Vec<String>,
{
    if items.len() < 2 || items.len() > MAX_MUTATION_FANOUT {
        return run_batch(items, run_item);
    }
    let mut key_sets: Vec<Vec<String>> = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_object() {
            return run_batch(items, run_item);
        }
        let paths = touched(item);
        if paths.is_empty() {
            return run_batch(items, run_item);
        }
        key_sets.push(paths.iter().map(|path| canonical_key(path)).collect());
    }
    for first in 0..key_sets.len() {
        for second in (first + 1)..key_sets.len() {
            if key_sets_conflict(&key_sets[first], &key_sets[second]) {
                return run_batch(items, run_item);
            }
        }
    }
    run_batch_parallel(items, MUTATION_PLAN, run_item)
}
fn key_sets_conflict(left: &[String], right: &[String]) -> bool {
    left.iter()
        .any(|a| right.iter().any(|b| keys_conflict(a, b)))
}
// 동일 경로 또는 조상·자손 관계('/' 경계 요구)만 충돌로 본다.
fn keys_conflict(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let prefix_of = |longer: &str, shorter: &str| {
        longer.len() > shorter.len()
            && longer.as_bytes()[shorter.len()] == b'/'
            && longer.starts_with(shorter)
    };
    prefix_of(a, b) || prefix_of(b, a)
}
// 1b. Adaptive worker count -----------------------------------------------------------------
fn adaptive_workers(total: usize, plan: BatchPlan) -> usize {
    if total <= 1 {
        return 1;
    }
    if total < plan.min_parallel {
        return 1;
    }
    plan.max_workers.min(total).max(1)
}
// 1c. Persistent worker pool ------------------------------------------------------------------
// Windows OS-thread spawns cost tens of microseconds each; sub-millisecond batches were
// dominated by them. Pool threads start lazily on the first parallel batch (cold initialize
// spawns nothing) and park on a condvar between jobs. A job is fanned out by pushing extra
// Arc clones of it; a worker that pops an exhausted job drops it immediately, and the caller
// drains the cursor itself so completion never depends on pool availability.
struct PoolJob {
    total: usize,
    cursor: AtomicUsize,
    completed: AtomicUsize,
    work: Box<dyn Fn(usize) + Send + Sync>,
    finished: Mutex<bool>,
    finished_cv: Condvar,
}
impl PoolJob {
    fn run(&self) {
        loop {
            let index = self.cursor.fetch_add(1, Ordering::Relaxed);
            if index >= self.total {
                break;
            }
            // 패닉한 항목도 완료로 세야 기다리는 호출이 끝남
            let _ = catch_unwind(AssertUnwindSafe(|| (self.work)(index)));
            if self.completed.fetch_add(1, Ordering::AcqRel) + 1 == self.total {
                *self.finished.lock().unwrap() = true;
                self.finished_cv.notify_all();
            }
        }
    }
}
struct PoolShared {
    queue: Mutex<VecDeque<Arc<PoolJob>>>,
    available: Condvar,
}
fn pool_shared() -> &'static Arc<PoolShared> {
    static POOL: OnceLock<Arc<PoolShared>> = OnceLock::new();
    POOL.get_or_init(|| {
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(VecDeque::new()),
            available: Condvar::new(),
        });
        // IO 바운드 플랜(FETCH 32, DOWNLOAD 16)은 코어 수 이상의 동시성이 유효하므로 풀은
        // 코어의 2배(상한 32)까지 키운다. CPU 바운드 플랜은 각 plan.max_workers가 이미
        // 코어 수 이하로 제한하니 풀 확대의 영향을 받지 않는다(유휴 워커는 condvar 파킹).
        let size = (available_parallelism() * 2).clamp(2, 32);
        for _ in 0..size {
            let worker_shared = Arc::clone(&shared);
            let _ = thread::Builder::new()
                .name("fs-mcp-batch".to_string())
                .spawn(move || pool_worker(worker_shared));
        }
        shared
    })
}
fn pool_worker(shared: Arc<PoolShared>) {
    loop {
        let job = {
            let mut queue = shared.queue.lock().unwrap();
            loop {
                if let Some(job) = queue.pop_front() {
                    break job;
                }
                queue = shared.available.wait(queue).unwrap();
            }
        };
        job.run();
    }
}
pub(crate) fn pool_execute<W>(total: usize, extra_workers: usize, work: W)
where
    W: Fn(usize) + Send + Sync + 'static,
{
    if total == 0 {
        return;
    }
    let job = Arc::new(PoolJob {
        total,
        cursor: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        work: Box::new(work),
        finished: Mutex::new(false),
        finished_cv: Condvar::new(),
    });
    if extra_workers > 0 {
        let shared = pool_shared();
        let mut queue = shared.queue.lock().unwrap();
        for _ in 0..extra_workers {
            queue.push_back(Arc::clone(&job));
        }
        drop(queue);
        // 잡 수만큼만 깨운다: notify_all은 소배치마다 풀 전체(최대 32 스레드)를 깨워
        // 트리비얼 3-item 배치 디스패치가 88µs였다. notify_one×N으로 10µs(실측 8.9배).
        for _ in 0..extra_workers {
            shared.available.notify_one();
        }
    }
    // Caller participates: the first index starts immediately with no wake latency, and even
    // with every pool worker busy elsewhere the job still finishes on this thread alone.
    job.run();
    let mut finished = job.finished.lock().unwrap();
    while !*finished {
        finished = job.finished_cv.wait(finished).unwrap();
    }
}
// 2. Create batch response ----------------------------------------------------------------
pub fn create_batch_response(tool_name: &str, items: Vec<BatchItem>, full: bool) -> RawResult {
    let host = current_client_host();
    let mode = effective_compress(host);
    let results: Vec<&RawResult> = items.iter().map(|item| &item.result).collect();
    let labels: usize = items
        .iter()
        .map(|item| item_label(item, full).len() + 4)
        .sum();
    let label_bytes = BATCH_HEADER_BYTES + BATCH_META_BYTES + labels;
    let budget = whole_reply_budget(host, mode, host_output_bytes(host), &results, label_bytes);
    batch_response_within(tool_name, items, full, budget, mode)
}
fn batch_response_within(
    tool_name: &str,
    mut items: Vec<BatchItem>,
    full: bool,
    budget: usize,
    mode: CompressMode,
) -> RawResult {
    let total = items.len();
    let failed = items.iter().filter(|item| item.result.is_error).count();
    for item in &mut items {
        if !full {
            shorten_success(tool_name, item, mode);
        }
        drop_text_fields(tool_name, &mut item.result, mode);
    }
    let succeeded = total - failed;
    let copies = if failed == total {
        error_text_copies(mode)
    } else {
        1
    };

    // 항목 라벨
    let mut labels: Vec<String> = items.iter().map(|item| item_label(item, full)).collect();

    // Per-item response quotas
    let (envelope_bytes, item_overhead) = match mode {
        CompressMode::Off => (BATCH_ENVELOPE_BYTES, ITEM_OVERHEAD_BYTES),
        CompressMode::Lossless => (BATCH_META_BYTES, 0),
    };
    let label_bytes: usize = labels.iter().map(|label| wire_len(label, mode) + 4).sum();
    let head_bytes = envelope_bytes + BATCH_HEADER_BYTES * copies;
    let room = budget.checked_sub(head_bytes + label_bytes * copies);
    let (texts, rows): (Vec<usize>, Vec<usize>) = items
        .iter()
        .map(|entry| {
            let text = content_bytes(&entry.result, copies, mode, budget);
            let row = structured_bytes(&entry.result, budget, mode) + item_overhead;
            (text, row)
        })
        .unzip();
    // 온전한 파일은 크기 필드가 빠져 null 만 남음
    let sizes: Vec<usize> = items
        .iter()
        .zip(texts.iter().zip(&rows))
        .map(|(entry, (text, row))| {
            let is_whole = mode == CompressMode::Lossless && shows_whole_file(&entry.result);
            text + if is_whole { NULL_ROW_BYTES } else { *row }
        })
        .collect();
    let floor_sizes = |sizes: &[usize], least: usize| -> Vec<usize> {
        items
            .iter()
            .zip(sizes)
            .map(|(entry, size)| ((least + entry.summary.len() * 2) * copies).min(*size))
            .collect()
    };
    let floors = floor_sizes(&sizes, MIN_ITEM_QUOTA);
    let text_floors = floor_sizes(&texts, MIN_ITEM_QUOTA);
    let mut notes = String::new();
    let quotas = match room {
        Some(room) if floors.iter().sum::<usize>() <= room => {
            // 절단 항목 몫을 줄여 온전한 항목 우선
            item_quotas(&sizes, &floor_sizes(&sizes, MIN_CUT_QUOTA), room)
        }
        // 구조화 행 우선 양보
        Some(room) if text_floors.iter().sum::<usize>() <= room => {
            item_quotas(&texts, &text_floors, room)
                .into_iter()
                .zip(&rows)
                .map(|(quota, row)| quota.map(|bytes| bytes + row))
                .collect()
        }
        _ => {
            let costs = ItemCosts {
                texts,
                text_floors,
                rows,
            };
            let room = budget.saturating_sub(head_bytes);
            let (summary, quotas) = fit_crowded_batch(
                tool_name,
                &mut items,
                &mut labels,
                &costs,
                room,
                copies,
                mode,
            );
            notes = summary;
            quotas
        }
    };
    let scope = TruncateScope::Item(tool_name);
    for (entry, quota) in items.iter_mut().zip(quotas) {
        if let Some(quota) = quota {
            enforce_payload_budget(&mut entry.result, quota, copies, mode, scope);
        }
    }
    let item_truncated = items.iter().any(|entry| {
        entry
            .result
            .meta
            .get("outputTruncated")
            .and_then(Value::as_bool)
            == Some(true)
    });
    let output_truncated = item_truncated || !notes.is_empty();
    let retained_bytes: usize = items
        .iter()
        .flat_map(|entry| &entry.result.content)
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::len)
        .sum();
    let estimated = 32 + total * 48 + retained_bytes;
    let mut text_buf = String::with_capacity(estimated);
    let _ = write!(&mut text_buf, "{tool_name}: {succeeded}/{total} succeeded");
    if failed > 0 {
        let _ = write!(&mut text_buf, ", {failed} failed");
    }
    text_buf.push('\n');
    text_buf.push_str(&notes);
    text_buf.push('\n');
    let mut merged = 0usize;
    for (position, (item, label)) in items.iter().zip(&labels).enumerate() {
        // 요약 줄 번호로만 표시한 항목, 앞줄에 합친 항목
        if label.is_empty() || position < merged {
            continue;
        }
        let repeats = if full || !CHANGE_TOOLS.contains(&tool_name) {
            0
        } else {
            count_repeats(&items[position..])
        };
        merged = position + 1 + repeats;
        if repeats > 0 {
            let last = item.index + repeats;
            let _ = write!(
                &mut text_buf,
                "- [{}-{last}] OK {}",
                item.index, item.summary
            );
        } else {
            text_buf.push_str(label);
        }
        let has_text = item
            .result
            .content
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .any(|text| !text.trim().is_empty());
        if has_text {
            text_buf.push_str(if full { "\n" } else { ": " });
        }
        for (block_index, text) in item
            .result
            .content
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .filter(|_| has_text)
            .enumerate()
        {
            if block_index > 0 {
                text_buf.push(' ');
            }
            if full {
                text_buf.push_str(text);
                continue;
            }
            for (segment_index, segment) in text.split('\n').enumerate() {
                if segment_index > 0 {
                    text_buf.push(' ');
                }
                text_buf.push_str(segment);
            }
        }
        text_buf.push_str(if full { "\n\n" } else { "\n" });
    }
    while text_buf.ends_with('\n') {
        text_buf.pop();
    }
    // 비텍스트 블록 항목 순서 수집 (텍스트 블록 뒤 부착)
    let mut media_blocks: Vec<Value> = Vec::new();
    for item in &mut items {
        let (media, texts): (Vec<Value>, Vec<Value>) = std::mem::take(&mut item.result.content)
            .into_iter()
            .partition(|block| block.get("type").and_then(Value::as_str) != Some("text"));
        item.result.content = texts;
        media_blocks.extend(media);
    }
    // Consume items so RawResult.content / structured can be moved out directly.
    // Compact entries carry {index, ok, data}: the request echo, the result wrapper, and the
    // ok-duplicating isError flag all re-send what the caller and batch text already hold.
    let compact = compact_enabled();
    let structured_results: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let BatchItem {
                index,
                summary: _,
                input,
                result,
            } = item;
            if compact {
                let shown_whole = mode == CompressMode::Lossless && shows_whole_file(&result);
                let mut entry = Map::new();
                entry.insert("index".to_string(), json!(index));
                entry.insert("ok".to_string(), json!(!result.is_error));
                // lossless는 본문 안내문이 절단 표시
                if mode == CompressMode::Off
                    && result.meta.get("outputTruncated").and_then(Value::as_bool) == Some(true)
                {
                    entry.insert("truncated".to_string(), Value::Bool(true));
                }
                if let Some(mut data) = result.structured
                    && !data.is_null()
                {
                    if shown_whole && let Some(fields) = data.as_object_mut() {
                        fields.retain(|key, _| !matches!(key.as_str(), "bytes" | "lineCount"));
                    }
                    // 절단 안내문 계산용 값
                    if mode == CompressMode::Lossless
                        && tool_name == "read-whole-files"
                        && let Some(fields) = data.as_object_mut()
                    {
                        fields.remove("startLine");
                    }
                    entry.insert("data".to_string(), data);
                }
                return Value::Object(entry);
            }
            json!({
              "index": index,
              "input": input.unwrap_or(Value::Null),
              "ok": !result.is_error,
              "result": {
                "content": result.content,
                "structuredContent": result.structured,
                "isError": result.is_error
              }
            })
        })
        .collect();

    let mut result = RawResult::structured(
        text_buf,
        json!({
          "failedCount": failed,
          "results": structured_results,
          "succeededCount": succeeded,
          "toolName": tool_name,
          "totalCount": total
        }),
    );
    result.content.extend(media_blocks);
    result.is_error = failed == total && total > 0;
    if output_truncated {
        result
            .meta
            .insert("outputTruncated".to_string(), Value::Bool(true));
    }
    result
}
// 2a. Whole-first quotas ------------------------------------------------------
// 작은 항목부터 온전히 담고 나머지만 균등 절단
const MIN_ITEM_QUOTA: usize = 1_024;
const MIN_CUT_QUOTA: usize = 640;
const NULL_ROW_BYTES: usize = 5;
const BATCH_HEADER_BYTES: usize = 64;
const BATCH_ENVELOPE_BYTES: usize = 672;
const BATCH_META_BYTES: usize = 32;
// 합계가 예산 안인 최소 몫 전제 (초과 시 절단 없음)
fn item_quotas(sizes: &[usize], floors: &[usize], budget: usize) -> Vec<Option<usize>> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&index| sizes[index]);
    let mut quotas = vec![None; sizes.len()];
    let mut remaining = budget;
    let mut reserved: usize = floors.iter().sum();
    if reserved > budget {
        return quotas;
    }
    for (position, &index) in order.iter().enumerate() {
        if sizes[index] + reserved - floors[index] <= remaining {
            remaining -= sizes[index];
            reserved -= floors[index];
            continue;
        }
        let extra = (remaining - reserved) / (order.len() - position);
        for &cut in &order[position..] {
            quotas[cut] = Some(floors[cut] + extra);
        }
        break;
    }
    quotas
}
// 2a-1. Crowded batch ---------------------------------------------------------
// Labels plus minimum shares exceed the budget. What stays, in order: every failed item number,
// failed names, failure messages, then item text; the notes say what was left out.
struct ItemCosts {
    texts: Vec<usize>,
    text_floors: Vec<usize>,
    rows: Vec<usize>,
}
const HIDDEN_NOTE_BYTES: usize = 192;
// 항목마다 남길 실패 사유 최소 크기
const MIN_REASON_BYTES: usize = 64;
const NOT_SHOWN: &str = " (not shown)";
// 재실행 금지 대상
const CHANGE_TOOLS: &[&str] = &[
    "write-file",
    "replace-text-block",
    "edit-lines-by-number",
    "replace-pattern-in-files",
    "create-folder",
    "copy-path",
    "move-path",
    "delete-path-permanently",
    "download-url-to-file",
];
fn fit_crowded_batch(
    tool_name: &str,
    items: &mut [BatchItem],
    labels: &mut [String],
    costs: &ItemCosts,
    room: usize,
    copies: usize,
    mode: CompressMode,
) -> (String, Vec<Option<usize>>) {
    let mut quotas = vec![None; items.len()];
    let (failed, passed): (Vec<usize>, Vec<usize>) =
        (0..items.len()).partition(|&index| items[index].result.is_error);
    let list_bytes = room / copies / 8;
    let line_cost = |text: &str| (wire_len(text, mode) + 4) * copies;
    let hide = |item: &mut BatchItem| {
        item.result.content.clear();
        let truncated = ("outputTruncated".to_string(), Value::Bool(true));
        item.result.meta.extend([truncated]);
    };

    // 실패 번호
    let mut notes = String::new();
    if !failed.is_empty() {
        let numbers: Vec<usize> = failed.iter().map(|&index| items[index].index).collect();
        let _ = writeln!(
            &mut notes,
            "failed items: {}",
            index_ranges(&numbers, list_bytes)
        );
    }
    let hidden_note = if passed.is_empty() {
        0
    } else {
        // 번호 하나는 구분자 포함 8바이트 이내
        list_bytes.min(passed.len() * 8) + HIDDEN_NOTE_BYTES
    };
    let mut left = room.saturating_sub(line_cost(&notes) + hidden_note * copies);

    // 실패 이름과 줄인 사유
    let failed_labels: usize = failed.iter().map(|&index| line_cost(&labels[index])).sum();
    let least_reasons: usize = failed
        .iter()
        .map(|&index| costs.texts[index].min(MIN_REASON_BYTES * copies))
        .sum();
    let names_fit = failed_labels + least_reasons <= left;
    if names_fit && !failed.is_empty() {
        left -= failed_labels;
        let sizes: Vec<usize> = failed
            .iter()
            .map(|&index| costs.texts[index].min(MIN_ITEM_QUOTA * copies))
            .collect();
        let floors: Vec<usize> = sizes
            .iter()
            .map(|size| *size.min(&(left / failed.len())))
            .collect();
        let shares = item_quotas(&sizes, &floors, left);
        for ((&index, size), share) in failed.iter().zip(&sizes).zip(shares) {
            let share = share.unwrap_or(*size).min(*size);
            left -= share;
            if share < costs.texts[index] {
                let message = shorten_message(&items[index], share / copies, mode);
                hide(&mut items[index]);
                items[index].result.content.push(text_content(message));
            }
        }
    }
    let mut failed_names = String::new();
    if !names_fit {
        failed_names = list_failed_names(items, &failed, left / copies, mode);
        left = 0;
        for &index in &failed {
            labels[index].clear();
            items[index].result.content.clear();
        }
    }

    // 성공 항목: 작은 것부터 번호 순
    let name_line = |item: &BatchItem| format!("- [{}] OK {}{NOT_SHOWN}", item.index, item.summary);
    let names: usize = passed
        .iter()
        .map(|&index| line_cost(&name_line(&items[index])).max(line_cost(&labels[index])))
        .sum();
    let named = names <= left / 2;
    if named {
        left -= names;
    }
    let mut order = passed;
    order.sort_by_key(|&index| costs.texts[index] > MIN_ITEM_QUOTA);
    let mut used = 0usize;
    let shown = order
        .iter()
        .take_while(|&&index| {
            let label = if named { 0 } else { line_cost(&labels[index]) };
            used += label + costs.text_floors[index];
            used <= left
        })
        .count();
    let hidden = order.split_off(shown);
    if !named {
        left -= order
            .iter()
            .map(|&index| line_cost(&labels[index]))
            .sum::<usize>();
    }
    let sizes: Vec<usize> = order.iter().map(|&index| costs.texts[index]).collect();
    let floors: Vec<usize> = order
        .iter()
        .map(|&index| costs.text_floors[index])
        .collect();
    for (&index, share) in order.iter().zip(item_quotas(&sizes, &floors, left)) {
        quotas[index] = share.map(|bytes| bytes + costs.rows[index]);
    }

    // 생략 번호와 후속 안내
    let mut numbers: Vec<usize> = hidden.iter().map(|&index| items[index].index).collect();
    numbers.sort_unstable();
    for &index in &hidden {
        labels[index] = if named {
            name_line(&items[index])
        } else {
            String::new()
        };
        hide(&mut items[index]);
    }
    if !numbers.is_empty() {
        let advice = if CHANGE_TOOLS.contains(&tool_name) {
            "they succeeded and only their text is left out, so do not run them again"
        } else {
            "to read them, call again with only these items, a few at a time"
        };
        let _ = writeln!(
            &mut notes,
            "{} OK items not shown to fit the client output limit: {}; {advice}",
            numbers.len(),
            index_ranges(&numbers, list_bytes)
        );
    }
    notes.push_str(&failed_names);
    (notes, quotas)
}
// 연속 번호 구간 표기
fn index_ranges(numbers: &[usize], limit: usize) -> String {
    let mut text = String::new();
    let mut listed = 0usize;
    for run in numbers.chunk_by(|left, right| left + 1 == *right) {
        let range = match run {
            [only] => only.to_string(),
            _ => format!("{}-{}", run[0], run[run.len() - 1]),
        };
        // 남은 개수 표기 여유
        if text.len() + range.len() + 24 > limit {
            let _ = write!(&mut text, " and {} more", numbers.len() - listed);
            break;
        }
        if listed > 0 {
            text.push_str(", ");
        }
        text.push_str(&range);
        listed += run.len();
    }
    text
}
fn shorten_message(item: &BatchItem, share: usize, mode: CompressMode) -> String {
    let text = item
        .result
        .content
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .unwrap_or("");
    // 말줄임표와 줄바꿈 여유
    let end = wire_prefix_end(text, share.saturating_sub(8), mode);
    if end == text.len() {
        return text.to_string();
    }
    format!("{}…", &text[..end])
}
// 종류별 첫 사유와 공통 폴더를 뺀 실패 이름
fn list_failed_names(
    items: &[BatchItem],
    failed: &[usize],
    room: usize,
    mode: CompressMode,
) -> String {
    let mut folder = items[failed[0]].summary.as_str();
    for &index in failed {
        let same = folder
            .char_indices()
            .zip(items[index].summary.chars())
            .find(|((_, left), right)| left != right)
            .map_or(
                folder.len().min(items[index].summary.len()),
                |((end, _), _)| end,
            );
        folder = &folder[..same];
    }
    folder = &folder[..folder.rfind(['/', '\\']).map_or(0, |slash| slash + 1)];

    let mut text = "reasons, first item of each kind that fits:\n".to_string();
    let mut kinds: Vec<String> = Vec::new();
    for &index in failed {
        let kind = shorten_message(&items[index], 40, mode);
        if kinds.contains(&kind) {
            continue;
        }
        let reason = shorten_message(&items[index], room / 8, mode).replace('\n', " ");
        let line = format!("[{}] {reason}\n", items[index].index);
        if !kinds.is_empty() && wire_len(&text, mode) + wire_len(&line, mode) > room / 4 {
            break;
        }
        text.push_str(&line);
        kinds.push(kind);
    }
    let heading = if folder.is_empty() {
        "failed names:\n".to_string()
    } else {
        format!("failed names under {folder}\n")
    };
    text.push_str(&heading);
    let mut used = wire_len(&text, mode);
    for (listed, &index) in failed.iter().enumerate() {
        let item = &items[index];
        let line = format!("[{}] {}\n", item.index, &item.summary[folder.len()..]);
        // 남은 개수 줄 여유
        used += wire_len(&line, mode);
        if used + 64 > room {
            let _ = writeln!(
                &mut text,
                "and {} more failed items, by number above",
                failed.len() - listed
            );
            break;
        }
        text.push_str(&line);
    }
    text
}
// 2a-2. Item label ------------------------------------------------------------
fn item_label(item: &BatchItem, full: bool) -> String {
    let status = if item.result.is_error { "ERROR" } else { "OK" };
    let first_text = item
        .result
        .content
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .unwrap_or("");
    // 1. 경로 헤더 중복 라벨 생략
    if full && same_path_label(&item.summary, first_text.lines().next().unwrap_or("")) {
        return format!("- [{}] {status}", item.index);
    }

    // 2. 손실 사본과 줄인 사본의 원본 크기
    let structured = item.result.structured.as_ref();
    let mut lossy_note = String::new();
    if let Some(source_bytes) = structured.and_then(|data| data["lossyFrom"].as_u64()) {
        lossy_note = format!(", lossy copy of {source_bytes} bytes");
    }
    if let Some(source_bytes) = structured.and_then(|data| data["downscaledFrom"].as_u64()) {
        lossy_note = format!(", fit within 2000x2000 from {source_bytes} bytes");
    }

    // 3. 이미지 항목 요약 (블록은 최상위 content로 이동)
    let mut image_note = String::new();
    let image = item
        .result
        .content
        .iter()
        .find(|block| block.get("type").and_then(Value::as_str) == Some("image"));
    if let Some(block) = image {
        let data = block.get("data").and_then(Value::as_str).unwrap_or("");
        let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
        let bytes = (data.len() / 4 * 3).saturating_sub(padding);
        let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("");
        image_note = format!(" ({mime}, {bytes} bytes{lossy_note})");
    }
    format!("- [{}] {status} {}{image_note}", item.index, item.summary)
}
// 2a-3. Short success line ----------------------------------------------------
// - 라벨의 경로, 요청에 있던 값은 다시 싣지 않음. 실패 항목은 그대로
// - 상대 경로와 ~ 는 실제 위치를 덧붙임
fn shorten_success(tool_name: &str, item: &mut BatchItem, mode: CompressMode) {
    let result = &mut item.result;
    let Some(data) = result.structured.as_ref().filter(|_| !result.is_error) else {
        return;
    };
    let text = result
        .content
        .first()
        .and_then(|block| block["text"].as_str());
    let Some(mut note) = success_note(tool_name, data, text.unwrap_or_default()) else {
        return;
    };
    // off는 구조화 필드에 위치가 남음
    if mode == CompressMode::Lossless
        && let Some(place) = resolved_place(&item.summary, data)
    {
        let gap = if note.is_empty() { "" } else { " " };
        let _ = write!(&mut note, "{gap}at {place}");
    }
    result.content.clear();
    if !note.is_empty() {
        result.content.push(text_content(note));
    }
    if mode == CompressMode::Lossless && CHANGE_TOOLS.contains(&tool_name) {
        result.structured = None;
    }
}
// None = 본문 유지
fn success_note(tool_name: &str, data: &Value, text: &str) -> Option<String> {
    let mut note = match tool_name {
        "replace-text-block" => match data["replacements"].as_u64()? {
            1 => String::new(),
            count => format!("{count} replacements"),
        },
        // 이어지는 줄 편집의 기준
        "edit-lines-by-number" => {
            let (start, end) = (data["start_line"].as_u64()?, data["end_line"].as_u64()?);
            let lines = if start == end {
                format!("line {start}")
            } else {
                format!("lines {start}-{end}")
            };
            let (action, total) = (data["action"].as_str()?, data["total_lines"].as_u64()?);
            format!("{action} {lines}, file now {total} lines")
        }
        "write-file" => format!("{} bytes", data["bytes"].as_u64()?),
        "delete-path-permanently" if data["removed"] == false => "already absent".to_string(),
        "copy-path" if !data["skippedLinks"].is_null() => return None,
        "create-folder" | "copy-path" | "move-path" | "delete-path-permanently" => String::new(),
        "get-path-info" if data["missing"] == true => "missing".to_string(),
        "get-path-info" => {
            let head = format!("{}: ", data["path"].as_str()?);
            return text.strip_prefix(&head).map(str::to_string);
        }
        _ => return None,
    };
    if let Some(encoding) = data["encoding"].as_str() {
        let gap = if note.is_empty() { "" } else { ", " };
        let _ = write!(&mut note, "{gap}{encoding}");
    }
    // 교체로 바뀐 인코딩과 줄 끝
    if let Some(converted) = data["converted"].as_str() {
        let _ = write!(&mut note, ", {converted}");
    }
    Some(note)
}
// 요청 표기와 다른 실제 경로 (복사와 이동은 양쪽 모두)
fn resolved_place(requested: &str, data: &Value) -> Option<String> {
    let single = data["path"].as_str().or_else(|| data["file_path"].as_str());
    if let Some(path) = single {
        return (comparable_label(requested) != comparable_label(path)).then(|| path.to_string());
    }
    let (source, destination) = (data["source"].as_str()?, data["destination"].as_str()?);
    let is_same = requested.split_once(" -> ").is_some_and(|(from, to)| {
        comparable_label(from) == comparable_label(source)
            && comparable_label(to) == comparable_label(destination)
    });
    (!is_same).then(|| format!("{source} -> {destination}"))
}
// 구분자, 끝 구분자, 대소문자 차이를 없앤 비교형
fn comparable_label(text: &str) -> String {
    text.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}
// 바로 뒤에 이어지는 같은 성공 항목 수
fn count_repeats(items: &[BatchItem]) -> usize {
    let first = &items[0];
    let is_plain = |item: &BatchItem| {
        !item.result.is_error && item.result.meta.get("outputTruncated").is_none()
    };
    if !is_plain(first) {
        return 0;
    }
    let repeats = items[1..].iter().take_while(|item| {
        is_plain(item)
            && item.summary == first.summary
            && item.result.content == first.result.content
    });
    repeats.count()
}
// 본문이 파일 전체라 크기와 줄 수를 따로 알릴 필요가 없음
fn shows_whole_file(result: &RawResult) -> bool {
    let Some(data) = result.structured.as_ref() else {
        return false;
    };
    let (Some(path), Some(bytes)) = (data["path"].as_str(), data["bytes"].as_u64()) else {
        return false;
    };
    let body = result
        .content
        .first()
        .and_then(|block| block["text"].as_str());
    data["lineCount"].is_u64()
        && body
            .and_then(|text| text.strip_prefix(path)?.strip_prefix(":\n"))
            .is_some_and(|text| text.len() as u64 == bytes)
}
// 2b. Header dedupe -----------------------------------------------------------
fn same_path_label(summary: &str, first_line: &str) -> bool {
    let Some(header) = first_line.strip_suffix(':') else {
        return false;
    };
    !summary.is_empty() && comparable_label(summary) == comparable_label(header)
}
// 3. Summarize input --------------------------------------------------------------------
fn summarize_input(input: &Value) -> String {
    if let Some(path) = input
        .get("path")
        .or_else(|| input.get("file_path"))
        .and_then(Value::as_str)
    {
        return path.to_string();
    }
    if let (Some(source), Some(destination)) = (
        input.get("source").and_then(Value::as_str),
        input.get("destination").and_then(Value::as_str),
    ) {
        return format!("{source} -> {destination}");
    }
    if let Some(session_id) = input.get("sessionId").and_then(Value::as_str) {
        return session_id.to_string();
    }
    if let Some(pid) = input.get("pid").and_then(Value::as_i64) {
        return pid.to_string();
    }
    // Truncate at 80 chars; the sink stops the serializer once the label is covered, so a
    // large inline input (convert-html-to-text html) is never serialized in full.
    const MAX_SUMMARY: usize = 80;
    let mut sink = LabelSink {
        bytes: Vec::with_capacity(LABEL_SINK_BYTES),
    };
    let _ = serde_json::to_writer(&mut sink, input);
    let mut serialized = String::from_utf8_lossy(&sink.bytes).into_owned();
    if serialized.chars().count() > MAX_SUMMARY {
        let truncated: String = serialized.chars().take(MAX_SUMMARY).collect();
        serialized = format!("{truncated}…");
    }
    serialized
}
// 라벨 80자 분량 상한 (UTF-8 4바이트 기준)
const LABEL_SINK_BYTES: usize = 400;
struct LabelSink {
    bytes: Vec<u8>,
}
impl std::io::Write for LabelSink {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        let room = LABEL_SINK_BYTES - self.bytes.len();
        self.bytes
            .extend_from_slice(&chunk[..chunk.len().min(room)]);
        if chunk.len() > room {
            return Err(std::io::Error::other("label limit reached"));
        }
        Ok(chunk.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::response::{max_output_bytes, normalize_within};

    #[test]
    fn retain_escaped_batch_item_previews() {
        let inputs: Vec<Value> = (0..3)
            .map(|index| json!({ "path": format!("marker-{index}") }))
            .collect();
        let entries = run_batch(&inputs, |input| {
            RawResult::text(format!(
                "{}: 한글\n{}",
                input["path"].as_str().unwrap(),
                "\"\\\n".repeat(6_000)
            ))
        });
        let response = create_batch_response("read-whole-files", entries, true);
        let envelope = crate::core::response::normalize_tool_result(
            "read-whole-files",
            response,
            std::time::Duration::ZERO,
        );
        let standard = &envelope["structuredContent"];
        let text = standard["data"]["content"][0]["text"].as_str().unwrap();
        for index in 0..3 {
            assert!(text.contains(&format!("marker-{index}: 한글")));
            assert_eq!(
                standard["data"]["structuredContent"]["results"][index]["truncated"],
                true
            );
        }
        assert!(serde_json::to_vec(standard).unwrap().len() <= max_output_bytes());
    }
    #[test]
    fn water_filling_hands_small_item_budget_to_large_items() {
        // 균등 분할 유휴 예산 회수
        let inputs: Vec<Value> = (0..5)
            .map(|index| json!({ "path": format!("item-{index}") }))
            .collect();
        let entries = run_batch(&inputs, |input| {
            let label = input["path"].as_str().unwrap();
            let size = if label.ends_with('0') || label.ends_with('1') {
                300
            } else {
                40_000
            };
            RawResult::text(format!("{label}:\n{}", "x".repeat(size)))
        });
        let response = create_batch_response("read-whole-files", entries, true);
        let envelope = crate::core::response::normalize_tool_result(
            "read-whole-files",
            response,
            std::time::Duration::ZERO,
        );
        let standard = serde_json::to_vec(&envelope["structuredContent"]).unwrap();
        assert!(standard.len() <= max_output_bytes(), "{}", standard.len());
        assert!(
            standard.len() * 10 >= max_output_bytes() * 8,
            "used only {} bytes",
            standard.len()
        );
    }
    // 예산별 파일 배치 응답 (본문, 절단 여부)
    fn read_files(
        files: &[(&str, String)],
        offsets: &[usize],
        budget: usize,
        mode: CompressMode,
    ) -> (String, bool) {
        let inputs: Vec<Value> = files
            .iter()
            .zip(offsets)
            .map(|((path, body), offset)| json!({ "path": path, "body": body, "offset": offset }))
            .collect();
        let entries = run_batch(&inputs, |input| {
            let path = input["path"].as_str().unwrap().replace('/', "\\");
            let offset = input["offset"].as_u64().unwrap() as usize;
            let body = input["body"].as_str().unwrap();
            let window: String = body.chars().skip(offset).collect();
            RawResult::structured(
                format!("{path}:\n{window}"),
                json!({ "path": path, "bytes": body.len(), "lineCount": 9, "offset": offset }),
            )
        });
        let response = batch_response_within("read-whole-files", entries, true, budget, mode);
        let envelope = normalize_within(
            "read-whole-files",
            response,
            std::time::Duration::ZERO,
            budget,
            mode,
        );
        let cut = envelope["_meta"]["fsMcpResult"]["outputTruncated"] == true;
        let (text, wire_bytes) = match mode {
            CompressMode::Lossless => {
                let text = envelope["content"][0]["text"].as_str().unwrap();
                (text, text.len())
            }
            CompressMode::Off => {
                let standard = &envelope["structuredContent"];
                let text = standard["data"]["content"][0]["text"].as_str().unwrap();
                (text, serde_json::to_vec(standard).unwrap().len())
            }
        };
        assert!(wire_bytes <= budget, "{wire_bytes} > {budget}");
        (text.to_string(), cut)
    }
    // 절단 항목 본문과 이어 읽기 offset
    fn shown_body<'a>(text: &'a str, path: &str) -> (&'a str, Option<usize>) {
        let header = format!("{}:\n", path.replace('/', "\\"));
        let start = text.find(&header).unwrap() + header.len();
        let rest = &text[start..];
        let Some((body, notice)) = rest.split_once("\n[truncated: kept ") else {
            return (rest, None);
        };
        // 다음 항목의 절단문
        if body.contains("\n\n- [") {
            return (rest, None);
        }
        let cursor = notice.split_once("next: offset=").unwrap().1;
        let offset = cursor.split([' ', ']']).next().unwrap().parse().unwrap();
        (body, Some(offset))
    }
    // 편집 배치 응답 (실패 번호는 1부터)
    fn edit_reply(count: usize, failed: &[usize], mode: CompressMode) -> String {
        let inputs: Vec<Value> = (1..=count)
            .map(|index| {
                let path = format!("C:/work/project/src/file-{index}.rs");
                json!({ "file_path": path, "failed": failed.contains(&index) })
            })
            .collect();
        let entries = run_batch(&inputs, |input| {
            let path = input["file_path"].as_str().unwrap().replace('/', "\\");
            if input["failed"] == true {
                return RawResult::error(format!("old_string was not found in {path}"));
            }
            RawResult::structured(
                format!("Edited {path} (1 replacements)"),
                json!({ "file_path": path, "replacements": 1, "bytes": 12_345, "eolMode": "lf" }),
            )
        });
        let response = batch_response_within("replace-text-block", entries, false, 20_000, mode);
        reply_text("replace-text-block", response, 20_000, mode)
    }
    // 예산 확인을 거친 배치 본문
    fn reply_text(tool: &str, response: RawResult, budget: usize, mode: CompressMode) -> String {
        let elapsed = std::time::Duration::ZERO;
        let mut envelope = normalize_within(tool, response, elapsed, budget, mode);
        // 이미지는 클라이언트가 따로 계량
        let blocks = envelope["content"].as_array_mut().unwrap();
        blocks.retain(|block| block["type"] == "text");
        if envelope["isError"] == true {
            let whole = serde_json::to_vec(&envelope).unwrap().len();
            let limit = if mode == CompressMode::Off {
                budget
            } else {
                budget * 2
            };
            assert!(whole <= limit, "{whole} > {limit}");
        }
        if mode == CompressMode::Lossless {
            let text = envelope["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= budget, "{} > {budget}", text.len());
            return text.to_string();
        }
        let standard = &envelope["structuredContent"];
        let bytes = serde_json::to_vec(standard).unwrap().len();
        assert!(bytes <= budget, "{bytes} > {budget}");
        let text = &standard["data"]["content"][0]["text"];
        text.as_str().unwrap().to_string()
    }
    // 표지 뒤 번호 목록과 생략 개수
    fn listed_numbers(text: &str, before: &str) -> (Vec<usize>, usize) {
        let head = text.split("\n\n").next().unwrap();
        let Some((_, rest)) = head.split_once(before) else {
            return (Vec::new(), 0);
        };
        let list = rest.split([';', '\n']).next().unwrap();
        let (list, more) = match list.split_once(" and ") {
            Some((list, more)) => (list, more.trim_end_matches(" more").parse().unwrap()),
            None => (list, 0),
        };
        let numbers = list
            .split(", ")
            .filter(|range| !range.is_empty())
            .flat_map(|range| {
                let (from, to) = range.split_once('-').unwrap_or((range, range));
                from.parse::<usize>().unwrap()..=to.parse::<usize>().unwrap()
            })
            .collect();
        (numbers, more)
    }
    #[test]
    fn failed_items_are_named_in_every_batch_size() {
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            for count in [70, 120, 1_000] {
                for failed in [1, count / 2, count] {
                    let text = edit_reply(count, &[failed], mode);
                    let summary = format!(
                        "replace-text-block: {}/{count} succeeded, 1 failed\n",
                        count - 1
                    );
                    assert!(text.starts_with(&summary), "{text}");
                    let line = format!(
                        "- [{failed}] ERROR C:/work/project/src/file-{failed}.rs: Error: old_string was not found in C:\\work\\project\\src\\file-{failed}.rs\n"
                    );
                    assert!(
                        format!("{text}\n").contains(&line),
                        "{mode:?} {count} {text}"
                    );
                    assert!(!text.contains("[truncated"), "{text}");
                }
            }
        }
        let text = edit_reply(1_000, &[500], CompressMode::Lossless);
        assert!(text.contains("\nfailed items: 500\n"), "{text}");
        assert!(text.contains("do not run them again"), "{text}");
    }
    #[test]
    fn all_failed_batch_names_items_before_reasons() {
        for (count, mode) in [
            (70, CompressMode::Lossless),
            (120, CompressMode::Lossless),
            (1_000, CompressMode::Lossless),
            (70, CompressMode::Off),
            (120, CompressMode::Off),
        ] {
            let failed: Vec<usize> = (1..=count).collect();
            let text = edit_reply(count, &failed, mode);
            let summary = format!("replace-text-block: 0/{count} succeeded, {count} failed\n");
            assert!(text.starts_with(&summary), "{text}");
            assert!(text.contains("old_string was not found"), "{text}");
            for index in failed {
                let name = format!("file-{index}.rs");
                let shown = text.contains(&format!("\n[{index}] {name}"))
                    || text.contains(&format!("- [{index}] ERROR C:/work/project/src/{name}"));
                assert!(shown, "{mode:?} {count} {index}\n{text}");
            }
        }
        // 네 번 복제되는 오류 봉투는 이름 일부와 남은 개수
        let failed: Vec<usize> = (1..=1_000).collect();
        let text = edit_reply(1_000, &failed, CompressMode::Off);
        assert!(text.contains("\nfailed items: 1-1000\n"), "{text}");
        assert!(
            text.contains("more failed items, by number above"),
            "{text}"
        );
        // 종류별 사유, 실패 행 표지 없음
        let text = edit_reply(1_000, &failed, CompressMode::Lossless);
        assert!(
            text.contains("\n[1] Error: old_string was not found in"),
            "{text}"
        );
        assert!(!text.contains("\"truncated\":true"), "{text}");
    }
    #[test]
    fn crowded_read_batch_lists_files_not_shown() {
        let names: Vec<String> = (1..=30)
            .map(|index| format!("C:/file-{index}.txt"))
            .collect();
        let files: Vec<(&str, String)> = names
            .iter()
            .map(|name| (name.as_str(), "한글 line of text\n".repeat(2_000)))
            .collect();
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            let (text, cut) = read_files(&files, &[0; 30], 20_000, mode);
            assert!(cut && text.starts_with("read-whole-files: 30/30 succeeded\n"));
            // off는 봉투와 이스케이프 몫 제외
            let least = if mode == CompressMode::Off {
                15_000
            } else {
                17_000
            };
            assert!(text.len() > least, "{mode:?} used only {}", text.len());
            let (hidden, more) = listed_numbers(&text, "client output limit: ");
            assert!(more == 0 && (1..30).contains(&hidden.len()), "{hidden:?}");
            assert!(text.contains("to read them, call again with only these items"));
            for (position, name) in names.iter().enumerate() {
                let line = format!("- [{}] OK {name} (not shown)", position + 1);
                assert_eq!(
                    text.contains(&line),
                    hidden.contains(&(position + 1)),
                    "{text}"
                );
                if !hidden.contains(&(position + 1)) {
                    let (body, next) = shown_body(&text, name);
                    assert!(body.len() > 400 && next.is_some(), "{name} {}", body.len());
                }
            }
        }
    }
    #[test]
    fn change_tools_match_the_catalog() {
        // 배치 응답을 쓰지 않는 변경 도구
        let single = [
            "stage-git-changes",
            "commit-git-staged",
            "amend-git-commit",
            "run-redis-command",
            "run-sqlite-sql",
        ];
        let catalog = crate::protocol::catalog::tool_catalog();
        let mut changing: Vec<&str> = catalog
            .iter()
            .filter(|tool| tool["annotations"]["readOnlyHint"] == false)
            .map(|tool| tool["name"].as_str().unwrap())
            .filter(|name| !single.contains(name))
            .collect();
        changing.sort_unstable();
        let mut listed = CHANGE_TOOLS.to_vec();
        listed.sort_unstable();
        assert_eq!(changing, listed);
    }
    #[test]
    fn random_batches_stay_in_budget_and_report_every_item() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut pick = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as usize
        };
        let pieces = [
            "한글 경로 문장 ",
            "say \"hi\"\n",
            "a\\b\t",
            "plain text ",
            "🙂\u{1}",
            "x",
        ];
        let tools = [
            "read-whole-files",
            "read-file-lines",
            "replace-text-block",
            "search-file-contents",
        ];
        for round in 0..150 {
            let mode = [CompressMode::Lossless, CompressMode::Off][pick(2)];
            let budget = [4_096, 9_000, 20_000, 30_000][pick(4)];
            let largest_batch = [4, 40, 200, 1_500][pick(4)];
            let count = 1 + pick(largest_batch);
            let (failure_rate, longest_name) = ([0, 2, 50, 100][pick(4)], [1, 8, 40][pick(3)]);
            let largest = [20, 300, 3_000][pick(3)];
            let items: Vec<BatchItem> = (1..=count)
                .map(|index| {
                    let folder = pieces[[0, 3][pick(2)]].repeat(1 + pick(longest_name));
                    let summary = format!("C:/{folder}/{index}.txt");
                    let body = pieces[pick(pieces.len())].repeat(pick(largest));
                    let mut result = RawResult::structured(
                        format!("{summary}:\n{body}"),
                        json!({ "path": summary, "bytes": body.len(), "note": "n".repeat(pick(90)) }),
                    );
                    if pick(100) < failure_rate {
                        result = RawResult::error(body);
                    } else if pick(20) == 0 {
                        let image = json!({ "type": "image", "data": "A".repeat(4_000), "mimeType": "image/png" });
                        result.content = vec![image];
                    }
                    BatchItem {
                        index,
                        summary,
                        input: None,
                        result,
                    }
                })
                .collect();
            let states: Vec<(String, bool)> = items
                .iter()
                .map(|item| (item.summary.clone(), item.result.is_error))
                .collect();
            let failed = states.iter().filter(|(_, is_error)| *is_error).count();
            let tool = tools[pick(tools.len())];
            let context = format!("round {round} {mode:?} {budget} {tool} {count} {failed}");
            let response = batch_response_within(tool, items, pick(2) == 0, budget, mode);
            let text = reply_text(tool, response, budget, mode);

            let mut summary = format!("{tool}: {}/{count} succeeded", count - failed);
            if failed > 0 {
                summary.push_str(&format!(", {failed} failed"));
            }
            assert_eq!(text.lines().next(), Some(summary.as_str()), "{context}");
            let (failed_numbers, more_failed) = listed_numbers(&text, "failed items: ");
            let (hidden_numbers, more_hidden) = listed_numbers(&text, "client output limit: ");
            let (mut missing_failed, mut missing_passed) = (0, 0);
            for (position, (name, is_error)) in states.iter().enumerate() {
                let index = position + 1;
                if *is_error {
                    let named = text.contains(&format!("- [{index}] ERROR {name}"));
                    missing_failed += usize::from(!named && !failed_numbers.contains(&index));
                } else {
                    let labelled = text.contains(&format!("- [{index}] OK"));
                    missing_passed += usize::from(!labelled && !hidden_numbers.contains(&index));
                }
            }
            assert!(missing_failed <= more_failed, "{context}\n{text}");
            assert!(missing_passed <= more_hidden, "{context}\n{text}");
        }
    }
    #[test]
    fn three_file_batch_uses_the_whole_budget() {
        // 실측 배치 (4,811 / 12,899 / 5,416 byte)
        let line = "- `path` is \"quoted\" text in a rule file.\n";
        let files = [
            ("C:/rules/main.md", line.repeat(200)[..4_811].to_string()),
            (
                "C:/rules/delegation.md",
                line.repeat(400)[..12_899].to_string(),
            ),
            (
                "C:/rules/planning.md",
                line.repeat(200)[..5_416].to_string(),
            ),
        ];
        let (text, cut) = read_files(&files, &[0; 3], 24_000, CompressMode::Lossless);
        assert!(!cut);
        assert!(files.iter().all(|(_, body)| text.contains(body.as_str())));

        let (text, cut) = read_files(&files, &[0; 3], 20_000, CompressMode::Lossless);
        assert!(cut);
        assert_eq!(text.matches("next: offset=").count(), 1, "{text}");
        assert!(text.contains(&files[0].1) && text.contains(&files[2].1));
        assert!(text.len() > 19_000, "used only {} bytes", text.len());
    }
    #[test]
    fn a_reply_that_fits_is_sent_whole() {
        // 남는 자리 약 100바이트
        let whole = [(
            "C:/near.txt",
            "short line of text\n".repeat(1_050)[..19_850].to_string(),
        )];
        let (text, cut) = read_files(&whole, &[0], 20_000, CompressMode::Lossless);
        assert!(!cut && text.len() > 19_880, "{}", text.len());
    }
    #[test]
    fn crowded_small_files_are_mostly_whole_and_cut_ones_cost_little() {
        let names: Vec<String> = (1..=30)
            .map(|index| format!("C:/work/project/src/file-{index}.rs"))
            .collect();
        let files: Vec<(&str, String)> = names
            .iter()
            .map(|name| (name.as_str(), "let value = 1;\n".repeat(100)))
            .collect();
        let (text, _) = read_files(&files, &[0; 30], 38_000, CompressMode::Lossless);
        let cut = text.matches("[truncated: kept ").count();
        assert!((1..=15).contains(&cut), "{cut} of 30 files are cut");
        assert!(text.len() > 35_000, "used only {}", text.len());
        assert!(!text.contains("\"truncated\":true"), "{text}");
        for notice in text.split("\n[truncated: ").skip(1) {
            assert!(notice.find(']').unwrap() < 60, "{notice}");
        }
    }
    #[test]
    fn batch_within_budget_is_never_cut() {
        // 이스케이프 많은 본문도 평문 크기로 판정
        let body = "{\"id\":1,\"path\":\"a\\\\b\"}\n".repeat(400)[..6_400].to_string();
        let files = [
            ("C:/a.json", body.clone()),
            ("C:/b.json", body.clone()),
            ("C:/c.json", body),
        ];
        let (text, cut) = read_files(&files, &[0; 3], 20_000, CompressMode::Lossless);
        assert!(!cut && !text.contains("[truncated"), "{}", text.len());
        // JSON 봉투는 이스케이프 크기로 판정
        let (_, cut) = read_files(&files, &[0; 3], 20_000, CompressMode::Off);
        assert!(cut);
    }
    #[test]
    fn small_files_stay_whole_beside_huge_ones() {
        let line = "0123456789abcdef\n";
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            let mixed = [
                ("C:/huge.txt", line.repeat(8_000)),
                ("C:/a.txt", line.repeat(100)),
                ("C:/b.txt", line.repeat(200)),
            ];
            let (text, _) = read_files(&mixed, &[0; 3], 20_000, mode);
            assert!(shown_body(&text, "C:/a.txt").1.is_none());
            assert!(shown_body(&text, "C:/b.txt").1.is_none());
            assert!(shown_body(&text, "C:/huge.txt").1.is_some());

            // 균등 분할이면 셋 다 절단
            let near = [
                ("C:/a.txt", line.repeat(470)),
                ("C:/b.txt", line.repeat(500)),
                ("C:/c.txt", line.repeat(560)),
            ];
            let (text, _) = read_files(&near, &[0; 3], 20_000, mode);
            assert_eq!(text.matches("next: offset=").count(), 1, "{mode:?}");

            let huge = [
                ("C:/a.txt", line.repeat(8_000)),
                ("C:/b.txt", line.repeat(8_000)),
                ("C:/c.txt", line.repeat(8_000)),
            ];
            let (text, _) = read_files(&huge, &[0; 3], 20_000, mode);
            for (path, _) in &huge {
                assert!(shown_body(&text, path).0.len() > 4_000, "{mode:?}");
            }
        }
    }
    #[test]
    fn cut_offsets_continue_without_gap_or_overlap() {
        // 줄바꿈 없는 한글은 문자 중간 절단 위험
        let korean = "한글 문장과 \"인용\" 🙂 줄입니다.\r\n".repeat(900);
        let solid = "가나다라마바사".repeat(1_500);
        let long_line = format!("{}\n{}", "x".repeat(1_500), "tail line\n".repeat(3_000));
        let files = [
            ("C:/ko.txt", korean),
            ("C:/solid.txt", solid),
            ("C:/long.txt", long_line),
        ];
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            for (path, whole) in &files {
                let neighbour = ("C:/other.txt", "z".repeat(9_000));
                let (mut offset, mut joined) = (0, String::new());
                for _ in 0..40 {
                    let batch = [(*path, whole.clone()), neighbour.clone()];
                    let (text, _) = read_files(&batch, &[offset, 0], 8_000, mode);
                    let (body, next) = shown_body(&text, path);
                    let Some(next) = next else {
                        let end = body.find("\n\n- [2]").unwrap();
                        joined.push_str(&body[..end]);
                        break;
                    };
                    assert!(next > offset, "{path} stalled at {offset}");
                    joined.push_str(body);
                    offset = next;
                }
                assert_eq!(&joined, whole, "{path} {mode:?}");
            }
        }
    }
    #[test]
    fn quotas_pack_whole_items_before_cutting() {
        let floors = [1_024; 3];
        assert_eq!(
            item_quotas(&[8_000, 9_000, 10_000], &floors, 19_000),
            [None, None, Some(2_000)]
        );
        assert_eq!(
            item_quotas(&[9_000, 9_000, 9_000], &floors, 27_000),
            [None; 3]
        );
        // 최소 몫 미달은 봉투 절단 위임
        assert_eq!(
            item_quotas(&[9_000, 9_000, 9_000], &floors, 3_000),
            [None; 3]
        );
        assert!(item_quotas(&[], &[], 100).is_empty());
    }
    #[test]
    fn every_large_batch_item_keeps_a_cursor() {
        let names: Vec<String> = (0..10)
            .map(|index| format!("C:/file-{index}.txt"))
            .collect();
        let files: Vec<(&str, String)> = names
            .iter()
            .map(|name| (name.as_str(), "short line of text\n".repeat(270)))
            .collect();
        let (text, _) = read_files(&files, &[0; 10], 20_000, CompressMode::Lossless);
        let cut = names
            .iter()
            .filter(|name| shown_body(&text, name).1.is_some())
            .count();
        assert_eq!(cut, text.matches("next: offset=").count());
        assert!((1..10).contains(&cut), "{cut}");
    }
    #[test]
    fn header_matching_summary_is_not_repeated() {
        let inputs = vec![json!({ "path": "C:/tmp/a.txt" })];
        let entries = run_batch(&inputs, |_| RawResult::text("C:\\tmp\\a.txt:\nbody"));
        let response = create_batch_response("read-whole-files", entries, true);
        let text = response.content[0]["text"].as_str().unwrap();
        assert!(text.contains("- [1] OK\nC:\\tmp\\a.txt:\nbody"), "{text}");
    }
    #[test]
    fn retain_partial_failure_error_context() {
        let inputs = vec![json!({ "path": "error" }), json!({ "path": "success" })];
        let entries = run_batch(&inputs, |input| {
            if input["path"] == "error" {
                RawResult::error("e".repeat(40_000))
            } else {
                RawResult::text("success marker")
            }
        });
        let response = create_batch_response("read-whole-files", entries, true);
        assert!(!response.is_error);
        let text = response.content[0]["text"].as_str().unwrap();
        assert!(text.bytes().filter(|byte| *byte == b'e').count() > 12_000);
        assert!(text.contains("success marker"));
        assert_eq!(
            response.structured.as_ref().unwrap()["results"][0]["ok"],
            false
        );
        assert_eq!(
            response.structured.as_ref().unwrap()["results"][0]["truncated"],
            true
        );
        let envelope = crate::core::response::normalize_tool_result(
            "read-whole-files",
            response,
            std::time::Duration::ZERO,
        );
        assert!(
            serde_json::to_vec(&envelope["structuredContent"])
                .unwrap()
                .len()
                <= max_output_bytes()
        );
    }
    #[test]
    fn parallel_batch_preserves_order() {
        let items: Vec<Value> = (0..24)
            .map(|index| json!({ "path": format!("C:/tmp/item-{index}") }))
            .collect();
        let results = run_batch_parallel(&items, READ_PLAN, |item| {
            RawResult::text(
                item.get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        });
        assert_eq!(results.len(), 24);
        for (index, item) in results.iter().enumerate() {
            assert_eq!(item.index, index + 1);
            let text = item.result.content[0]["text"].as_str().unwrap();
            assert!(text.ends_with(&format!("item-{index}")), "{text}");
        }
    }
    #[test]
    fn small_batch_runs_inline_below_min_parallel() {
        // min_parallel 4 (STAT_PLAN)에서 2개는 인라인 실행: 결과만 검증(스레드 여부는 관측 불가).
        let items: Vec<Value> = (0..2)
            .map(|index| json!({ "path": format!("C:/tmp/{index}") }))
            .collect();
        let results = run_batch_parallel(&items, STAT_PLAN, |_| RawResult::text("ok"));
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|item| !item.result.is_error));
    }
    #[test]
    fn mutation_conflict_keys_require_boundary() {
        assert!(keys_conflict("c:/a/b", "c:/a/b"));
        assert!(keys_conflict("c:/a", "c:/a/b"));
        assert!(keys_conflict("c:/a/b", "c:/a"));
        assert!(!keys_conflict("c:/data", "c:/database"));
        assert!(!keys_conflict("c:/a/b", "c:/a/c"));
    }
    #[test]
    fn mutation_batch_runs_independent_items() {
        let items: Vec<Value> = (0..4)
            .map(|index| json!({ "path": format!("C:/tmp/mut-{index}.txt") }))
            .collect();
        let results = run_batch_mutation(
            &items,
            |item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .map(|path| vec![path.to_string()])
                    .unwrap_or_default()
            },
            |item| {
                RawResult::text(
                    item.get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )
            },
        );
        assert_eq!(results.len(), 4);
        for (index, item) in results.iter().enumerate() {
            assert!(
                item.result.content[0]["text"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("mut-{index}.txt"))
            );
        }
    }
    // 성공 한 줄, 같은 줄은 합치고 실패 사유는 그대로
    #[test]
    fn change_batches_keep_one_line_per_success_and_full_failures() {
        let inputs: Vec<Value> = ["a", "a", "a", "b", "a", "a"]
            .iter()
            .map(|name| json!({ "file_path": format!("C:/w/{name}.rs") }))
            .collect();
        let run = |mode: CompressMode| {
            let mut calls = 0;
            let entries = run_batch(&inputs, |input| {
                calls += 1;
                if calls == 5 {
                    return RawResult::error("old_string was not found\nclosest text is line 7");
                }
                let count = if input["file_path"] == "C:/w/b.rs" {
                    3
                } else {
                    1
                };
                RawResult::structured(
                    format!("Edited C:\\w ({count} replacements)"),
                    json!({ "file_path": input["file_path"], "replacements": count, "bytes": 9, "eolMode": "raw" }),
                )
            });
            let response =
                batch_response_within("replace-text-block", entries, false, 20_000, mode);
            reply_text("replace-text-block", response, 20_000, mode)
        };
        let expected = "replace-text-block: 5/6 succeeded, 1 failed\n\n- [1-3] OK C:/w/a.rs\n- [4] OK C:/w/b.rs: 3 replacements\n- [5] ERROR C:/w/a.rs: Error: old_string was not found closest text is line 7\n- [6] OK C:/w/a.rs";
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            assert_eq!(run(mode), expected, "{mode:?}");
        }
    }
    #[test]
    fn success_notes_keep_what_the_caller_did_not_send() {
        let cases = [
            ("replace-text-block", json!({ "replacements": 1 }), Some("")),
            (
                "replace-text-block",
                json!({ "replacements": 1, "encoding": "EUC-KR" }),
                Some("EUC-KR"),
            ),
            (
                "edit-lines-by-number",
                json!({ "action": "replace", "start_line": 3, "end_line": 5, "total_lines": 40 }),
                Some("replace lines 3-5, file now 40 lines"),
            ),
            (
                "edit-lines-by-number",
                json!({ "action": "delete", "start_line": 3, "end_line": 3, "total_lines": 2 }),
                Some("delete line 3, file now 2 lines"),
            ),
            (
                "write-file",
                json!({ "bytes": 12, "mode": "rewrite" }),
                Some("12 bytes"),
            ),
            (
                "write-file",
                json!({ "bytes": 8, "converted": "EUC-KR -> UTF-8, CRLF -> LF" }),
                Some("8 bytes, EUC-KR -> UTF-8, CRLF -> LF"),
            ),
            (
                "delete-path-permanently",
                json!({ "removed": true }),
                Some(""),
            ),
            (
                "delete-path-permanently",
                json!({ "removed": false }),
                Some("already absent"),
            ),
            ("copy-path", json!({ "source": "a" }), Some("")),
            (
                "copy-path",
                json!({ "source": "a", "skippedLinks": 2 }),
                None,
            ),
            (
                "get-path-info",
                json!({ "path": "C:/a", "len": 5 }),
                Some("5 bytes sha256=ab"),
            ),
            (
                "get-path-info",
                json!({ "path": "C:/a", "missing": true }),
                Some("missing"),
            ),
            ("read-whole-files", json!({ "bytes": 12 }), None),
            // 모르는 모양은 본문 유지
            ("replace-text-block", json!({ "bytes": 12 }), None),
        ];
        for (tool, data, expected) in cases {
            let note = success_note(tool, &data, "C:/a: 5 bytes sha256=ab");
            assert_eq!(note.as_deref(), expected, "{tool} {data}");
        }
    }
    #[test]
    fn relative_requests_show_where_the_change_landed() {
        let reply = |tool: &str, input: &Value, data: &Value, mode: CompressMode| {
            let entries = run_batch(std::slice::from_ref(input), |_| {
                let text = format!("{}: 8 bytes", data["path"].as_str().unwrap_or("done"));
                RawResult::structured(text, data.clone())
            });
            let response = batch_response_within(tool, entries, false, 4_096, mode);
            let text = reply_text(tool, response, 4_096, mode);
            text.lines().nth(2).unwrap().to_string()
        };
        let place = "C:\\main\\fx\\rel.txt";
        let edited = json!({ "file_path": place, "replacements": 1 });
        let lines = json!({ "file_path": place, "action": "delete", "start_line": 3, "end_line": 3, "total_lines": 2 });
        let known = json!({ "path": place });
        let written = json!({ "path": place, "bytes": 1 });
        let absent = json!({ "path": place, "removed": false });
        // (도구, 응답 필드, 짧은 문구)
        let singles = [
            ("write-file", &written, "1 bytes"),
            ("replace-text-block", &edited, ""),
            (
                "edit-lines-by-number",
                &lines,
                "delete line 3, file now 2 lines",
            ),
            ("create-folder", &known, ""),
            ("delete-path-permanently", &known, ""),
            ("delete-path-permanently", &absent, "already absent"),
            ("get-path-info", &known, "8 bytes"),
        ];
        for (tool, data, note) in singles {
            let key = if data["path"].is_null() {
                "file_path"
            } else {
                "path"
            };
            for sent in ["fx/rel.txt", "~/fx/rel.txt", "/main/fx/rel.txt"] {
                let line = reply(tool, &json!({ key: sent }), data, CompressMode::Lossless);
                let gap = if note.is_empty() { "" } else { " " };
                let expected = format!("- [1] OK {sent}: {note}{gap}at {place}");
                assert_eq!(line, expected, "{tool}");
            }
            // 절대 경로는 짧은 형태 유지
            for sent in ["C:/main/fx/rel.txt", "c:\\main/fx\\rel.txt/"] {
                let line = reply(tool, &json!({ key: sent }), data, CompressMode::Lossless);
                let tail = if note.is_empty() { "" } else { ": " };
                assert_eq!(line, format!("- [1] OK {sent}{tail}{note}"), "{tool}");
            }
        }

        // 복사와 이동은 한쪽만 상대여도 양쪽 표시
        let moved = json!({ "source": "C:\\main\\a.txt", "destination": "C:\\main\\b.txt" });
        for tool in ["copy-path", "move-path"] {
            for (from, to) in [("a.txt", "b.txt"), ("C:/main/a.txt", "b.txt")] {
                let input = json!({ "source": from, "destination": to });
                let line = reply(tool, &input, &moved, CompressMode::Lossless);
                let expected =
                    format!("- [1] OK {from} -> {to}: at C:\\main\\a.txt -> C:\\main\\b.txt");
                assert_eq!(line, expected, "{tool}");
            }
            let input = json!({ "source": "C:/main/a.txt", "destination": "C:/main/b.txt" });
            let line = reply(tool, &input, &moved, CompressMode::Lossless);
            assert_eq!(line, "- [1] OK C:/main/a.txt -> C:/main/b.txt", "{tool}");
        }

        // off는 구조화 필드가 위치를 실음
        let input = json!({ "path": "fx/rel.txt" });
        let line = reply("write-file", &input, &written, CompressMode::Off);
        assert_eq!(line, "- [1] OK fx/rel.txt: 1 bytes");
    }
    #[test]
    fn whole_file_reads_drop_size_fields_and_slices_keep_them() {
        let read = |body: &str, bytes: usize| {
            let inputs = [json!({ "path": "C:/a.txt" })];
            let entries = run_batch(&inputs, |_| {
                RawResult::structured(
                    format!("C:/a.txt:\n{body}"),
                    json!({ "path": "C:/a.txt", "bytes": bytes, "lineCount": 2 }),
                )
            });
            let mode = CompressMode::Lossless;
            let response = batch_response_within("read-whole-files", entries, true, 4_096, mode);
            reply_text("read-whole-files", response, 4_096, mode)
        };
        assert!(read("한글\nx", 8).ends_with("한글\nx"));
        assert!(
            read("part", 900).ends_with("[meta] {\"results\":[{\"bytes\":900,\"lineCount\":2}]}")
        );
        let cut = read(&"long line\n".repeat(2_000), 20_000);
        assert!(
            cut.contains("\"bytes\":20000") && cut.contains("next: offset="),
            "{cut}"
        );
    }
    #[test]
    fn compact_summary_flattens_newlines_to_spaces() {
        // compact 요약은 1항목 1라인이므로 본문 개행이 공백으로 접혀야 함.
        let items = vec![json!({ "path": "C:/tmp/a.txt" })];
        let results = run_batch(&items, |_| RawResult::text("first\nsecond\nthird"));
        let response = create_batch_response("read-whole-files", results, false);
        let text = response.content[0]["text"].as_str().unwrap();
        assert!(text.ends_with("C:/tmp/a.txt: first second third"), "{text}");
        assert_eq!(text.lines().count(), 3, "{text}");
    }

    #[test]
    fn parallel_batch_items_see_caller_cancel_flag() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _scope = enter_cancel_scope(Some(std::sync::Arc::clone(&flag)));
        let items: Vec<Value> = (0..8).map(|index| json!({ "path": index })).collect();
        let plan = BatchPlan {
            min_parallel: 2,
            max_workers: 4,
        };
        let results = run_batch_parallel(&items, plan, |_| {
            let seen = current_cancel_flag()
                .is_some_and(|current| current.load(std::sync::atomic::Ordering::Relaxed));
            RawResult::text(if seen { "cancelled" } else { "missing" })
        });
        assert_eq!(results.len(), 8);
        for item in &results {
            assert_eq!(item.result.content[0]["text"], "cancelled");
        }
    }
}
