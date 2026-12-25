//! tree.rs
//! core::process::tree
//!
//! One external tool run with everything it starts: a Job Object on Windows, a process group elsewhere.
//! A read is ended at once. A git command that changes the repository is stopped so that no lock file stays behind:
//! an index write is ended and its own locks removed, and a commit loses only its hooks, after which git undoes or completes the rest itself.
//! Lock files are matched to the ended processes through the pid files git writes with core.lockfilePid.
//! A guard process (the server executable in worker mode) stops a long run when the server itself is killed; plain reads on Windows need none, because the job closes with the server.
//!

use super::isolate;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// git 이 인덱스 잠금을 잡거나 실패하기까지의 시간
const LOCK_SETTLE: Duration = Duration::from_millis(150);
// 훅이 끝난 뒤 git 의 마무리 한도
const GIT_GRACE: Duration = Duration::from_secs(5);
const STOP_POLL: Duration = Duration::from_millis(5);
// 짧은 실행의 감시 프로세스 생략
const GUARD_AFTER: Duration = Duration::from_millis(100);
const PID_LOCK_SUFFIX: &str = "~pid.lock";

// 1. Repository change --------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    // 인덱스 파일 하나만 교체
    Index,
    Commit,
    // 지정 파일 커밋 (필터 실행 포함)
    CommitPaths,
}
impl ChangeKind {
    fn label(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Commit => "commit",
            Self::CommitPaths => "commit-paths",
        }
    }
    fn from_label(label: &str) -> Option<Self> {
        [Self::Index, Self::Commit, Self::CommitPaths]
            .into_iter()
            .find(|kind| kind.label() == label)
    }
}
#[derive(Clone, Debug)]
pub struct GitChange {
    pub worktree: PathBuf,
    pub kind: ChangeKind,
}

// 2. Process tree -------------------------------------------------------------
pub(in crate::core) struct ProcessTree {
    pub(in crate::core) child: Child,
    plan: StopPlan,
    // 정상 종료 뒤 남은 자손 허용 (git 의 fsmonitor 등)
    keeps_background: bool,
    started: Instant,
    guard: Option<Child>,
    guard_tried: bool,
    #[cfg(windows)]
    job: Option<job::Job>,
}
impl ProcessTree {
    pub(in crate::core) fn start(
        command: &mut Command,
        change: Option<GitChange>,
        keeps_background: bool,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let started_ms = unix_ms(SystemTime::now());
        let child = command.spawn()?;
        // spawn 직후 편입 (CREATE_SUSPENDED + ntdll 재개는 백신 휴리스틱 회피로 미사용)
        // 저장소 변경은 서버가 죽어도 감시 프로세스가 정리하므로 닫힘 종료를 걸지 않음
        #[cfg(windows)]
        let job = job::Job::adopt(&child, change.is_none());
        Ok(Self {
            plan: StopPlan {
                pid: child.id(),
                started_ms,
                change,
            },
            child,
            keeps_background,
            started: Instant::now(),
            guard: None,
            guard_tried: false,
            #[cfg(windows)]
            job,
        })
    }
    // 자손까지 한 번에 끝낼 수 있는 상태
    pub(in crate::core) fn is_grouped(&self) -> bool {
        #[cfg(windows)]
        return self.job.is_some();
        #[cfg(not(windows))]
        true
    }
    // 대기 중 호출: 오래 걸리는 실행에 감시 프로세스 1회 기동
    pub(in crate::core) fn watch(&mut self) {
        let is_guarded_by_job = cfg!(windows) && self.plan.change.is_none();
        if self.guard_tried || is_guarded_by_job || self.started.elapsed() < GUARD_AFTER {
            return;
        }
        self.guard_tried = true;
        #[cfg(windows)]
        let Some(job) = &self.job else {
            return;
        };
        let Some(mut guard) = isolate::spawn_guard() else {
            return;
        };
        #[cfg(windows)]
        let handles = job.share_with(&self.child, &guard);
        #[cfg(not(windows))]
        let handles = Some((0, 0));
        let is_ready = handles.is_some_and(|(process, group)| {
            let mut line = isolate::guard_line(&self.plan.to_job(process, group));
            line.push('\n');
            guard
                .stdin
                .as_mut()
                .is_some_and(|input| input.write_all(line.as_bytes()).is_ok())
        });
        self.guard = Some(guard);
        if !is_ready {
            self.release_guard();
        }
    }
    // 도구와 자손 종료 (저장소 변경은 잠금 파일까지 정리)
    pub(super) fn stop(&mut self) {
        #[cfg(windows)]
        self.plan
            .stop(&mut Root::Own(&mut self.child), self.job.as_ref());
        #[cfg(not(windows))]
        self.plan.stop(&mut Root::Own(&mut self.child));
    }
    // 읽기 전용 도구의 종료 명령 (종료 확인은 호출자 몫)
    pub(in crate::core) fn order_exit(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        #[cfg(unix)]
        signal_group(self.plan.pid, SIGKILL);
        // 이미 끝난 프로세스의 kill 실패는 정상
        let _ = self.child.kill();
    }
    fn release_guard(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            let _ = guard.kill();
            // Windows 는 회수할 좀비가 없어 종료를 기다리지 않음
            #[cfg(unix)]
            let _ = guard.wait();
        }
    }
}
impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take().filter(|_| self.keeps_background) {
            job.linger();
        }
        self.release_guard();
    }
}

// 3. Stop plan ----------------------------------------------------------------
struct StopPlan {
    pid: u32,
    started_ms: u64,
    change: Option<GitChange>,
}
impl StopPlan {
    fn to_job(&self, process: usize, group: usize) -> Value {
        let change = self.change.as_ref().map(|change| {
            json!({ "worktree": change.worktree.to_string_lossy(), "kind": change.kind.label() })
        });
        json!({
            "op": isolate::GUARD_OP,
            "pid": self.pid,
            "startedMs": self.started_ms,
            "process": process,
            "group": group,
            "change": change
        })
    }
    fn from_job(job: &Value) -> Option<Self> {
        let change = &job["change"];
        let change = if change.is_null() {
            None
        } else {
            Some(GitChange {
                worktree: PathBuf::from(change["worktree"].as_str()?),
                kind: ChangeKind::from_label(change["kind"].as_str()?)?,
            })
        };
        Some(Self {
            pid: u32::try_from(job["pid"].as_u64()?).ok()?,
            started_ms: job["startedMs"].as_u64()?,
            change,
        })
    }
    fn stop(&self, root: &mut Root<'_>, #[cfg(windows)] job: Option<&job::Job>) {
        // 1. 읽기 또는 이미 끝난 도구
        let settle = Duration::from_millis(
            (self.started_ms + LOCK_SETTLE.as_millis() as u64)
                .saturating_sub(unix_ms(SystemTime::now())),
        )
        .min(LOCK_SETTLE);
        let change = self.change.as_ref().filter(|_| !root.wait_exit(settle));
        let Some(change) = change else {
            #[cfg(windows)]
            root.end_tree(job);
            #[cfg(not(windows))]
            root.end_tree(self.pid);
            return;
        };
        let folders = GitFolders::locate(&change.worktree);
        let ended = BTreeSet::from([self.pid]);
        #[cfg(windows)]
        let mut ended = ended;

        // 2. git 스스로의 마무리
        let give_up_at = Instant::now() + GIT_GRACE;
        #[cfg(windows)]
        while let Some(job) = job
            && self.can_git_finish(change.kind, &folders)
            && Instant::now() < give_up_at
        {
            job.end_members_except(self.pid, &mut ended);
            if root.wait_exit(STOP_POLL) {
                job.terminate();
                folders.clear_locks(&ended, None);
                return;
            }
        }
        #[cfg(unix)]
        {
            // SIGTERM: git 이 자기 잠금 파일을 지우고 종료
            signal_group(self.pid, SIGTERM);
            while Instant::now() < give_up_at {
                if root.wait_exit(STOP_POLL) {
                    signal_group(self.pid, SIGKILL);
                    folders.clear_locks(&ended, None);
                    return;
                }
            }
        }

        // 3. 강제 종료와 잠금 정리
        #[cfg(windows)]
        {
            ended.extend(job.map(job::Job::member_ids).unwrap_or_default());
            root.end_tree(job);
        }
        #[cfg(not(windows))]
        root.end_tree(self.pid);
        folders.clear_locks(&ended, Some(self));
    }
    // 훅만 끊어도 되는 단계 (필터가 끊기면 git 이 변환 전 내용을 커밋할 수 있음)
    #[cfg(windows)]
    fn can_git_finish(&self, kind: ChangeKind, folders: &GitFolders) -> bool {
        match kind {
            ChangeKind::Index => false,
            ChangeKind::Commit => true,
            ChangeKind::CommitPaths => {
                let staged = folders
                    .git_dir
                    .join(format!("next-index-{}.lock", self.pid));
                staged.metadata().is_ok_and(|meta| meta.len() > 0) || !folders.index_lock.exists()
            }
        }
    }
}
// 도구 자신: 서버의 자식 또는 감시 프로세스가 보는 남의 자식
enum Root<'a> {
    Own(&'a mut Child),
    Watched(WatchedProcess),
}
impl Root<'_> {
    fn wait_exit(&mut self, limit: Duration) -> bool {
        let give_up_at = Instant::now() + limit;
        loop {
            let has_exited = match self {
                Self::Own(child) => !matches!(child.try_wait(), Ok(None)),
                Self::Watched(process) => process.has_exited(),
            };
            let time_left = give_up_at.saturating_duration_since(Instant::now());
            if has_exited || time_left.is_zero() {
                return has_exited;
            }
            thread::sleep(time_left.min(Duration::from_millis(1)));
        }
    }
    #[cfg(windows)]
    fn end_tree(&mut self, job: Option<&job::Job>) {
        if let Some(job) = job {
            job.terminate();
        }
        self.end();
    }
    #[cfg(not(windows))]
    fn end_tree(&mut self, _pid: u32) {
        #[cfg(unix)]
        signal_group(_pid, SIGKILL);
        self.end();
    }
    fn end(&mut self) {
        match self {
            Self::Own(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Watched(_) => {
                self.wait_exit(GIT_GRACE);
            }
        }
    }
}
#[cfg(windows)]
struct WatchedProcess(std::os::windows::io::OwnedHandle);
#[cfg(windows)]
impl WatchedProcess {
    fn has_exited(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        }
        // SAFETY: 소유 중인 프로세스 핸들, 대기 없는 상태 조회
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == 0 }
    }
}
#[cfg(not(windows))]
struct WatchedProcess(u32);
#[cfg(not(windows))]
impl WatchedProcess {
    fn has_exited(&self) -> bool {
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.0) {
            // SAFETY: 인자만 받는 존재 확인
            return unsafe { kill(pid, 0) } != 0;
        }
        true
    }
}
#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
#[cfg(unix)]
fn signal_group(pid: u32, signal: i32) {
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: 인자만 받는 시스템 호출, 음수 pid는 자식 전용 그룹
        unsafe { kill(-pid, signal) };
    }
}

// 4. Guard process ------------------------------------------------------------
// 서버가 끊긴 뒤 실행: 서버 대신 같은 종료 절차 수행
pub(super) fn stop_orphaned_tree(job: &Value) {
    let Some(plan) = StopPlan::from_job(job) else {
        return;
    };
    #[cfg(windows)]
    {
        let handle = |key: &str| {
            job[key]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| *value != 0)
        };
        let (Some(process), Some(group)) = (handle("process"), handle("group")) else {
            return;
        };
        let (process, group) = job::Job::from_shared(process, group);
        plan.stop(&mut Root::Watched(WatchedProcess(process)), Some(&group));
    }
    #[cfg(not(windows))]
    plan.stop(&mut Root::Watched(WatchedProcess(plan.pid)));
}

// 5. Lock files ---------------------------------------------------------------
// 0.5.0 공개 API 유지
pub fn git_folder(worktree: &Path) -> PathBuf {
    GitFolders::locate(worktree).git_dir
}
// 작업 트리의 git 폴더 (연결된 worktree 는 자기 폴더와 공유 폴더)
pub struct GitFolders {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    index_lock: PathBuf,
}
impl GitFolders {
    pub fn locate(worktree: &Path) -> Self {
        let read_pointer = |file: &Path, prefix: &str, base: &Path| {
            let text = std::fs::read_to_string(file).ok()?;
            let target = text.strip_prefix(prefix)?.trim_end_matches(['\r', '\n']);
            (!target.is_empty()).then(|| base.join(target))
        };
        let marker = worktree.join(std::env::var_os("GIT_DIR").unwrap_or_else(|| ".git".into()));
        let git_dir = read_pointer(&marker, "gitdir: ", worktree).unwrap_or(marker);
        let common_dir =
            read_pointer(&git_dir.join("commondir"), "", &git_dir).unwrap_or(git_dir.clone());
        let mut index_lock = std::env::var_os("GIT_INDEX_FILE").map_or_else(
            || git_dir.join("index").into_os_string(),
            |index| worktree.join(index).into_os_string(),
        );
        index_lock.push(".lock");
        Self {
            git_dir,
            common_dir,
            index_lock: PathBuf::from(index_lock),
        }
    }
    // 끝낸 프로세스가 pid 파일로 밝힌 잠금만 삭제
    // forced: pid 파일이 없는 옛 git 을 강제 종료한 경우의 추정 근거
    fn clear_locks(&self, ended: &BTreeSet<u32>, forced: Option<&StopPlan>) {
        // 1. 잠금이 생기는 폴더 (refs 만 하위까지)
        let mut folders: Vec<PathBuf> = vec![self.git_dir.clone()];
        folders.extend(self.index_lock.parent().map(Path::to_path_buf));
        let objects = self.common_dir.join("objects");
        folders.extend([
            self.common_dir.clone(),
            self.common_dir.join("reftable"),
            objects.join("info"),
            objects.join("pack"),
            objects,
        ]);
        let mut ref_folders = vec![self.git_dir.join("refs"), self.common_dir.join("refs")];
        while let Some(folder) = ref_folders.pop() {
            let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
            ref_folders.extend(
                entries
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|entry| entry.path()),
            );
            folders.push(folder);
        }
        folders.sort();
        folders.dedup();

        // 2. pid 파일이 가리키는 잠금
        let mut is_owner_known = false;
        for folder in &folders {
            let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
            for entry in entries {
                let name = entry.file_name();
                let Some(locked) = name
                    .to_str()
                    .and_then(|name| name.strip_suffix(PID_LOCK_SUFFIX))
                else {
                    continue;
                };
                let owner = std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|text| text.strip_prefix("pid ")?.trim().parse::<u32>().ok());
                if owner.is_some_and(|owner| ended.contains(&owner)) {
                    is_owner_known = true;
                    remove_lock(&folder.join(format!("{locked}.lock")));
                    remove_lock(&entry.path());
                }
            }
        }

        // 3. pid 파일을 쓰지 않는 git
        let Some(plan) = forced.filter(|_| !is_owner_known) else {
            return;
        };
        let next_index = self.git_dir.join(format!("next-index-{}.lock", plan.pid));
        for lock in [&self.index_lock, &next_index] {
            let mut pid_file = lock.with_extension("").into_os_string();
            pid_file.push(PID_LOCK_SUFFIX);
            let is_recent = lock
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|time| unix_ms(time) >= plan.started_ms);
            if is_recent && !Path::new(&pid_file).exists() {
                remove_lock(lock);
            }
        }
    }
}
// 종료 직후 백신 검사 등으로 잠긴 파일 재시도
fn remove_lock(lock: &Path) {
    for _ in 0..20 {
        match std::fs::remove_file(lock) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                thread::sleep(STOP_POLL);
            }
            _ => return,
        }
    }
}
fn unix_ms(time: SystemTime) -> u64 {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
}

// 6. (내부) Job Object --------------------------------------------------------
#[cfg(windows)]
mod job {
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;
    use std::ptr;
    use std::sync::{Mutex, PoisonError};

    type Handle = *mut c_void;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_BASIC_PROCESS_ID_LIST: i32 = 3;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const DUPLICATE_SAME_ACCESS: u32 = 0x0002;
    const MEMBER_LIMIT: usize = 1024;

    // 끝난 git 호출이 남긴 자손 (서버 종료 시 핸들이 닫히며 함께 종료)
    static LINGERING: Mutex<Vec<Job>> = Mutex::new(Vec::new());

    // JOBOBJECT_EXTENDED_LIMIT_INFORMATION 배치
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }
    // JOBOBJECT_BASIC_PROCESS_ID_LIST 배치
    #[repr(C)]
    struct MemberList {
        assigned: u32,
        listed: u32,
        ids: [usize; MEMBER_LIMIT],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            class: i32,
            info: *mut c_void,
            size: u32,
            returned: *mut u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn IsProcessInJob(process: Handle, job: Handle, is_member: *mut i32) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn DuplicateHandle(
            source_process: Handle,
            source: Handle,
            target_process: Handle,
            target: *mut Handle,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
    }

    pub(super) struct Job(OwnedHandle);
    impl Job {
        // 실행 중 자식 편입 (실패 시 None, 자식 단독 종료로 후퇴)
        pub(super) fn adopt(child: &Child, ends_on_close: bool) -> Option<Self> {
            // SAFETY: 보안 속성·이름 없음, 반환 핸들은 바로 소유로 전환
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: 방금 만든 유효 핸들의 유일한 소유자
            let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
            if ends_on_close && !job.end_on_close() {
                return None;
            }
            // SAFETY: 작업·프로세스 핸들 모두 호출 동안 유효
            let is_adopted =
                unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) };
            (is_adopted != 0).then_some(job)
        }
        fn end_on_close(&self) -> bool {
            let limits = ExtendedLimits {
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                ..ExtendedLimits::default()
            };
            // SAFETY: 유효 작업 핸들, 구조체 크기 일치, 호출 중에만 읽기
            let configured = unsafe {
                SetInformationJobObject(
                    self.0.as_raw_handle(),
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&raw const limits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                )
            };
            configured != 0
        }
        pub(super) fn member_ids(&self) -> Vec<u32> {
            let mut members = MemberList {
                assigned: 0,
                listed: 0,
                ids: [0; MEMBER_LIMIT],
            };
            // SAFETY: 유효 작업 핸들, 구조체 크기 일치 (초과분은 잘린 목록)
            unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JOB_OBJECT_BASIC_PROCESS_ID_LIST,
                    (&raw mut members).cast(),
                    size_of::<MemberList>() as u32,
                    ptr::null_mut(),
                )
            };
            let listed = (members.listed as usize).min(MEMBER_LIMIT);
            members
                .ids
                .iter()
                .take(listed)
                .filter_map(|id| u32::try_from(*id).ok())
                .collect()
        }
        // 소속 프로세스 전체 종료
        pub(super) fn terminate(&self) {
            // SAFETY: 소유 중인 유효 작업 핸들
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
        pub(super) fn end_members_except(&self, kept: u32, ended: &mut BTreeSet<u32>) {
            for id in self.member_ids().into_iter().filter(|id| *id != kept) {
                let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
                // SAFETY: 인자만 받는 호출
                let process = unsafe { OpenProcess(access, 0, id) };
                if process.is_null() {
                    continue;
                }
                // SAFETY: 방금 연 유효 핸들의 유일한 소유자
                let process = unsafe { OwnedHandle::from_raw_handle(process) };
                // 목록 조회 뒤 재사용된 pid 제외
                let mut is_member = 0;
                // SAFETY: 두 핸들과 출력 변수 모두 호출 동안 유효
                let checked = unsafe {
                    IsProcessInJob(
                        process.as_raw_handle(),
                        self.0.as_raw_handle(),
                        &mut is_member,
                    )
                };
                if checked != 0 && is_member != 0 {
                    ended.insert(id);
                    // SAFETY: 종료 권한으로 연 유효 핸들
                    unsafe { TerminateProcess(process.as_raw_handle(), 1) };
                }
            }
        }
        // 남은 자손을 서버 수명에 묶고, 비워진 이전 작업 정리
        pub(super) fn linger(self) {
            let is_kept = !self.member_ids().is_empty() && self.end_on_close();
            let mut lingering = LINGERING.lock().unwrap_or_else(PoisonError::into_inner);
            lingering.retain(|job| !job.member_ids().is_empty());
            if is_kept {
                lingering.push(self);
            }
        }
        // 감시 프로세스 안에서만 유효한 (도구, 작업) 핸들 값
        pub(super) fn share_with(&self, child: &Child, guard: &Child) -> Option<(usize, usize)> {
            let share = |handle: Handle| {
                let mut shared: Handle = ptr::null_mut();
                // SAFETY: 세 핸들과 출력 변수 모두 호출 동안 유효
                let is_shared = unsafe {
                    DuplicateHandle(
                        GetCurrentProcess(),
                        handle,
                        guard.as_raw_handle(),
                        &mut shared,
                        0,
                        0,
                        DUPLICATE_SAME_ACCESS,
                    )
                };
                (is_shared != 0).then_some(shared as usize)
            };
            Some((
                share(child.as_raw_handle())?,
                share(self.0.as_raw_handle())?,
            ))
        }
        // share_with 가 이 프로세스에 만든 핸들 인수
        pub(super) fn from_shared(process: usize, group: usize) -> (OwnedHandle, Self) {
            // SAFETY: 서버가 이 프로세스로 복제한 핸들, 여기서만 1회 소유
            unsafe {
                (
                    OwnedHandle::from_raw_handle(process as Handle),
                    Self(OwnedHandle::from_raw_handle(group as Handle)),
                )
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rfm-tree-{label}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn plan(pid: u32, started_ms: u64) -> StopPlan {
        StopPlan {
            pid,
            started_ms,
            change: None,
        }
    }
    fn write_lock(folder: &Path, name: &str, owner: Option<u32>) {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join(format!("{name}.lock")), "x").unwrap();
        if let Some(owner) = owner {
            let pid_file = folder.join(format!("{name}{PID_LOCK_SUFFIX}"));
            std::fs::write(pid_file, format!("pid {owner}\n")).unwrap();
        }
    }

    #[test]
    fn only_locks_of_ended_processes_are_removed() {
        let dir = temp_dir("owner");
        let git_dir = dir.join(".git");
        let heads = git_dir.join("refs/heads/feature");
        let objects = git_dir.join("objects");
        write_lock(&git_dir, "index", Some(41));
        write_lock(&git_dir, "next-index-41", Some(41));
        write_lock(&heads, "mine", Some(42));
        write_lock(&objects, "maintenance", Some(42));
        write_lock(&git_dir, "HEAD", Some(77));
        write_lock(&heads, "other", None);
        let folders = GitFolders::locate(&dir);
        folders.clear_locks(&BTreeSet::from([41, 42]), Some(&plan(41, 0)));
        for gone in [
            git_dir.join("index.lock"),
            git_dir.join("index~pid.lock"),
            git_dir.join("next-index-41.lock"),
            heads.join("mine.lock"),
            heads.join("mine~pid.lock"),
            objects.join("maintenance.lock"),
        ] {
            assert!(!gone.exists(), "{}", gone.display());
        }
        for kept in [
            git_dir.join("HEAD.lock"),
            git_dir.join("HEAD~pid.lock"),
            heads.join("other.lock"),
        ] {
            assert!(kept.exists(), "{}", kept.display());
        }
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn lock_without_owner_needs_a_forced_end_and_a_recent_write() {
        let dir = temp_dir("old-git");
        let git_dir = dir.join(".git");
        let index_lock = git_dir.join("index.lock");
        let folders = GitFolders::locate(&{
            write_lock(&git_dir, "index", None);
            dir.clone()
        });
        let ended = BTreeSet::from([41]);
        // 스스로 끝난 git 은 남기지 않으므로 남의 잠금
        folders.clear_locks(&ended, None);
        assert!(index_lock.exists());
        // 시작 전부터 있던 잠금
        let future = unix_ms(SystemTime::now()) + 60_000;
        folders.clear_locks(&ended, Some(&plan(41, future)));
        assert!(index_lock.exists());
        // 다른 git 이 주인을 밝힌 잠금
        write_lock(&git_dir, "index", Some(77));
        folders.clear_locks(&ended, Some(&plan(41, 0)));
        assert!(index_lock.exists());
        std::fs::remove_file(git_dir.join("index~pid.lock")).unwrap();
        folders.clear_locks(&ended, Some(&plan(41, 0)));
        assert!(!index_lock.exists());
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn linked_worktree_locks_are_found_in_both_git_folders() {
        let dir = temp_dir("linked");
        let common = dir.join("main/.git");
        let linked = common.join("worktrees/side");
        let worktree = dir.join("side");
        std::fs::create_dir_all(&worktree).unwrap();
        write_lock(&linked, "index", Some(41));
        write_lock(&common, "packed-refs", Some(41));
        std::fs::write(linked.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", linked.display()),
        )
        .unwrap();
        GitFolders::locate(&worktree).clear_locks(&BTreeSet::from([41]), None);
        assert!(!linked.join("index.lock").exists());
        assert!(!common.join("packed-refs.lock").exists());
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn guard_job_round_trips_the_plan() {
        let sent = StopPlan {
            pid: 41,
            started_ms: 1_000,
            change: Some(GitChange {
                worktree: PathBuf::from("한글 folder"),
                kind: ChangeKind::CommitPaths,
            }),
        };
        let read = StopPlan::from_job(&sent.to_job(1, 2)).unwrap();
        assert_eq!((read.pid, read.started_ms), (41, 1_000));
        let change = read.change.unwrap();
        assert_eq!(change.kind, ChangeKind::CommitPaths);
        assert_eq!(change.worktree, PathBuf::from("한글 folder"));
        assert!(StopPlan::from_job(&json!({ "pid": 1 })).is_none());
    }
}
