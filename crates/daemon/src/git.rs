use std::cell::LazyCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use agent_protocol::{
    DiffFile, DiffLine, DiffLineKind, FileChange, TurnChanges, DIFF_NOT_A_REPO, MAX_TURN_FILES,
};
use anyhow::{bail, Context, Result};
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

async fn run_git(workdir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String> {
    run_git_with_input(workdir, args, extra_env, "").await
}

async fn run_git_with_input(
    workdir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    input: &str,
) -> Result<String> {
    // 用户的过滤器、hooks（比如 git-lfs）也要能找到
    let mut cmd = crate::user_env::command("git").await;
    // 中文等非 ASCII 的文件名原样输出，不转成 \346\226\207 这样的转义
    cmd.arg("-C").arg(workdir).args(["-c", "core.quotepath=false"]).args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let spawn_error = || format!("failed to spawn git {args:?}");
    let mut child = cmd.spawn().with_context(spawn_error)?;
    if let Some(mut stdin) = child.stdin.take() {
        // git 提前退出时写不进去，真正的原因在它的 stderr 里
        let _ = stdin.write_all(input.as_bytes()).await;
    }
    let out = child.wait_with_output().await.with_context(spawn_error)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn is_git_repo(path: &Path) -> bool {
    run_git(path, &["rev-parse", "--is-inside-work-tree"], &[])
        .await
        .map(|s| s == "true")
        .unwrap_or(false)
}

pub async fn create_worktree(
    repo_root: &Path,
    data_dir: &Path,
    session_id: &str,
) -> Result<PathBuf> {
    if !is_git_repo(repo_root).await {
        bail!("{} 不是 Git 仓库", repo_root.display());
    }

    let worktrees_dir = data_dir.join("worktrees");
    tokio::fs::create_dir_all(&worktrees_dir).await?;

    let wt_path = worktrees_dir.join(session_id);
    let short_id = &session_id[..session_id.len().min(8)];
    let branch_name = format!("agent-orch/{short_id}");

    let wt_str = wt_path.to_string_lossy().to_string();
    run_git(
        repo_root,
        &["worktree", "add", "-b", &branch_name, &wt_str],
        &[],
    )
    .await?;

    Ok(wt_path)
}

/// 一个只属于本次操作的临时索引，用完即删。
///
/// 从仓库现有的索引复制而来，这样没变过的文件不用重新读一遍；
/// 之后对它做什么都不会动到用户自己的暂存区。
struct TempIndex {
    path: String,
}

impl TempIndex {
    async fn new(workdir: &Path) -> Self {
        let path = std::env::temp_dir().join(format!("agent-orch-idx-{}", Uuid::new_v4()));
        if let Ok(real) = run_git(workdir, &["rev-parse", "--git-path", "index"], &[]).await {
            // 新仓库可能还没有索引文件，复制失败就从空索引开始
            let _ = tokio::fs::copy(workdir.join(real), &path).await;
        }
        Self {
            path: path.to_string_lossy().into_owned(),
        }
    }

    /// 再复制一份，两份之后各改各的
    async fn duplicate(&self) -> Result<Self> {
        let copy = Self {
            path: format!("{}-2", self.path),
        };
        match tokio::fs::copy(&self.path, &copy.path).await {
            // 新仓库里什么都没有时，连索引文件都还没有
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(copy),
        }
    }

    fn env(&self) -> [(&str, &str); 1] {
        [("GIT_INDEX_FILE", self.path.as_str())]
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(format!("{}.lock", self.path));
    }
}

/// 把工作区当前的全部文件（不含被忽略的）存成一个提交，挂在 `ref_name` 下。
/// 之后 `index` 里就是这份快照。
async fn snapshot_worktree(
    workdir: &Path,
    index: &TempIndex,
    ref_name: &str,
    message: &str,
) -> Result<()> {
    stage_everything(workdir, index).await?;
    commit_index(workdir, index, ref_name, message).await
}

/// 让 `index` 等于工作区当前的全部文件，不含被忽略的
async fn stage_everything(workdir: &Path, index: &TempIndex) -> Result<()> {
    // 标了 assume-unchanged 的文件改过也会被 add 跳过，恢复时却照样会被覆盖，所以先去掉这个标记
    let entries = run_git(workdir, &["ls-files", "-v", "-z"], &index.env()).await?;
    let flagged: Vec<&str> = entries
        .split('\0')
        .filter(|entry| entry.starts_with(|tag: char| tag.is_ascii_lowercase()))
        .filter_map(|entry| entry.get(2..))
        .collect();
    if !flagged.is_empty() {
        let args = ["update-index", "-z", "--no-assume-unchanged", "--stdin"];
        run_git_with_input(workdir, &args, &index.env(), &flagged.join("\0")).await?;
    }
    run_git(workdir, &["add", "-A"], &index.env()).await?;
    Ok(())
}

/// 把 `index` 里的内容存成一个提交，挂在 `ref_name` 下
async fn commit_index(
    workdir: &Path,
    index: &TempIndex,
    ref_name: &str,
    message: &str,
) -> Result<()> {
    let tree_oid = run_git(workdir, &["write-tree"], &index.env()).await?;

    let head_oid = run_git(workdir, &["rev-parse", "--verify", "HEAD"], &[])
        .await
        .ok();
    // 快照提交不依赖用户有没有配置 git 身份
    let identity = [
        "-c",
        "user.name=agent-orch",
        "-c",
        "user.email=agent-orch@localhost",
    ];
    let mut args = identity.to_vec();
    args.extend(["commit-tree", &tree_oid, "-m", message]);
    if let Some(parent) = head_oid.as_deref() {
        args.extend(["-p", parent]);
    }
    let commit_oid = run_git(workdir, &args, &[]).await?;
    run_git(workdir, &["update-ref", ref_name, &commit_oid], &[]).await?;
    Ok(())
}

pub async fn create_checkpoint(workdir: &Path, turn_id: &str) -> Result<Option<String>> {
    if !is_git_repo(workdir).await {
        return Ok(None);
    }
    let index = TempIndex::new(workdir).await;
    let ref_name = format!("refs/agent-orch/checkpoints/{turn_id}");
    let message = format!("agent-orch checkpoint {turn_id}");
    snapshot_worktree(workdir, &index, &ref_name, &message).await?;
    Ok(Some(ref_name))
}

/// 某一轮结束时的快照挂在哪个引用下
fn turn_end_ref(turn_id: &str) -> String {
    format!("refs/agent-orch/turns/{turn_id}")
}

/// 一轮结束时调用：存下此刻的文件，返回这一轮改动了哪些；没改文件时为 `None`。
///
/// 存成快照而不是只记行数，这样以后不管工作区又变成什么样，都还能看到这一轮具体改了什么。
pub async fn finish_turn(
    workdir: &Path,
    checkpoint_ref: &str,
    turn_id: &str,
) -> Result<Option<TurnChanges>> {
    let index = TempIndex::new(workdir).await;
    let message = format!("agent-orch turn {turn_id}");
    snapshot_worktree(workdir, &index, &turn_end_ref(turn_id), &message).await?;
    let (files, _) = get_turn_diff(workdir, checkpoint_ref, turn_id).await?;
    if files.is_empty() {
        return Ok(None);
    }
    Ok(Some(TurnChanges {
        file_count: files.len(),
        additions: files.iter().map(|f| f.additions).sum(),
        deletions: files.iter().map(|f| f.deletions).sum(),
        files: files
            .into_iter()
            .take(MAX_TURN_FILES)
            .map(|f| FileChange {
                path: f.path,
                additions: f.additions,
                deletions: f.deletions,
            })
            .collect(),
    }))
}

/// 某一轮从开始（检查点）到结束之间的改动。那一轮没有存过结束时的快照时报错。
pub async fn get_turn_diff(
    workdir: &Path,
    checkpoint_ref: &str,
    turn_id: &str,
) -> Result<(Vec<DiffFile>, String)> {
    let end = turn_end_ref(turn_id);
    let args = ["diff", "--unified=3", "--no-color", checkpoint_ref, &end, "--"];
    let raw_diff = run_git(workdir, &args, &[]).await?;
    Ok(finish_diff(workdir, &raw_diff, "").await)
}

/// 回退前、移除 Worktree 前的备份都挂在这个前缀下
pub const BACKUP_REF_PREFIX: &str = "refs/agent-orch/backups/";

/// 把工作区恢复成检查点时的样子，返回回退前那份工作区的备份引用。
///
/// 回退会丢掉检查点之后的所有改动（不管是谁改的），所以先把当前文件存成一个快照；
/// 备份存不下来就不回退。覆盖或删掉的每一个文件都在备份里，不在备份里的一律不碰。
/// 用户自己的暂存区不动，只改工作区里和检查点不一样的文件。
pub async fn restore_checkpoint(workdir: &Path, checkpoint_ref: &str) -> Result<String> {
    if !is_git_repo(workdir).await {
        bail!("workdir {} is not a git repository", workdir.display());
    }
    run_git(workdir, &["rev-parse", "--verify", checkpoint_ref], &[]).await?;

    let index = TempIndex::new(workdir).await;
    let backup_ref = format!("{BACKUP_REF_PREFIX}{}", unix_millis());
    let (target, backed_up) = async {
        stage_everything(workdir, &index).await?;
        // 从等于当前工作区的索引换成检查点，这样只有内容不同的文件会被重写
        let target = index.duplicate().await?;
        run_git(workdir, &["read-tree", "--reset", checkpoint_ref], &target.env()).await?;
        stage_ignored_files_in_the_way(workdir, &index, &target).await?;
        let message = format!("agent-orch backup before rewinding to {checkpoint_ref}");
        commit_index(workdir, &index, &backup_ref, &message).await?;
        Ok::<_, anyhow::Error>((target, list_index(workdir, &index).await?))
    }
    .await
    .context("could not back up the current files before rewinding")?;

    replace_worktree(workdir, checkpoint_ref, &target, &backed_up)
        .await
        .with_context(|| format!("回退前的文件已存成快照 {backup_ref}"))?;
    Ok(backup_ref)
}

/// 把工作区换成 `target`（检查点的索引）里的文件。多出来的只删掉 `backed_up` 里有的
async fn replace_worktree(
    workdir: &Path,
    checkpoint_ref: &str,
    target: &TempIndex,
    backed_up: &PathSet,
) -> Result<()> {
    // 先写回检查点里的文件（包括当时的 .gitignore），再清掉检查点里没有的：
    // 按当时的规则被忽略的文件（构建产物之类）即使 .gitignore 后来被删了也不会被清掉。
    let env = target.env();
    // 换行符等按检查点里的 .gitattributes 处理，不受后来改动的影响（旧版 Git 不认识这个变量，没有影响）
    let checkout_env = [env[0], ("GIT_ATTR_SOURCE", checkpoint_ref)];
    run_git(workdir, &["checkout-index", "--all", "--force"], &checkout_env).await?;
    // 不用 git clean：它会连后来才加进 .gitignore 的文件（.env、本地数据）一起删，而那些不在备份里
    let others = run_git(
        workdir,
        &["ls-files", "--others", "--exclude-standard", "-t", "-z"],
        &env,
    )
    .await?;
    let extra: Vec<String> = others
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("? "))
        .filter(|path| backed_up.contains(path))
        .map(str::to_string)
        .collect();
    if extra.is_empty() {
        return Ok(());
    }
    let restored = list_index(workdir, target).await?;
    let dir = workdir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // 磁盘上的写法和检查点里的不一样时，同一个文件会被当成多出来的
        let restored = file_ids(&dir, &restored);
        let extra: Vec<String> = extra
            .into_iter()
            .filter(|path| !file_id(&dir.join(path)).is_some_and(|id| restored.contains(&id)))
            .collect();
        remove_files(&dir, &extra)
    })
    .await?
}

/// 文件的身份。大小写或 Unicode 写法不同的两个路径可能是同一个文件，要靠它认出来
#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = path.symlink_metadata().ok()?;
    (!meta.is_dir()).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &Path) -> Option<(u64, u64)> {
    None
}

fn file_ids(workdir: &Path, paths: &PathSet) -> HashSet<(u64, u64)> {
    paths.paths.iter().filter_map(|path| file_id(&workdir.join(path))).collect()
}

/// 一批路径，相对于工作目录。文件系统不分大小写时，只差大小写的算同一个：
/// Git 记的写法和磁盘上的写法可能不一样
struct PathSet {
    ignore_case: bool,
    paths: HashSet<String>,
}

impl PathSet {
    fn new(ignore_case: bool) -> Self {
        Self { ignore_case, paths: HashSet::new() }
    }

    fn key(&self, path: &str) -> String {
        if self.ignore_case {
            path.to_ascii_lowercase()
        } else {
            path.to_string()
        }
    }

    fn insert(&mut self, path: &str) {
        self.paths.insert(self.key(path));
    }

    fn contains(&self, path: &str) -> bool {
        self.paths.contains(&self.key(path))
    }

    /// 再加上它们的各级上级目录
    fn with_parents(&self) -> Self {
        let paths = self.paths.iter().flat_map(|path| with_parents(path)).map(str::to_string);
        Self { ignore_case: self.ignore_case, paths: paths.collect() }
    }
}

/// 路径本身，然后是它的各级上级目录
fn with_parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |path| path.rsplit_once('/').map(|(dir, _)| dir))
}

/// 索引里的文件。不含子模块和嵌套的仓库：对它们只记了一个提交号，里面的文件不在其中
async fn list_index(workdir: &Path, index: &TempIndex) -> Result<PathSet> {
    let ignore_case = run_git(workdir, &["config", "--type=bool", "core.ignorecase"], &[])
        .await
        .is_ok_and(|value| value == "true");
    let raw = run_git(workdir, &["ls-files", "-s", "-z"], &index.env()).await?;
    let mut files = PathSet::new(ignore_case);
    for (meta, path) in raw.split('\0').filter_map(|entry| entry.split_once('\t')) {
        if !meta.starts_with(GITLINK) {
            files.insert(path);
        }
    }
    Ok(files)
}

/// 子模块和嵌套的仓库在 Git 里的模式
const GITLINK: &str = "160000 ";

/// 恢复检查点会覆盖掉、但因为现在被忽略而没进 `index` 的文件，强制加进去；加不进去就报错。
///
/// 比如检查点里有 `notes.txt`，之后它被加进了 .gitignore 又改过：`git add -A` 会跳过它，
/// 而恢复时它会被写回旧内容。`target` 是检查点的索引。
async fn stage_ignored_files_in_the_way(
    workdir: &Path,
    index: &TempIndex,
    target: &TempIndex,
) -> Result<()> {
    // 内容和检查点一样的不用管。另用一份来比：写回时要靠 `target` 里没有文件信息，
    // 才会把只改了大小写的文件名也改回来
    let probe = target.duplicate().await?;
    run_git(workdir, &["update-index", "-q", "--refresh"], &probe.env()).await?;
    let args = ["diff-files", "--relative", "--ignore-submodules=dirty", "-z"];
    let changed = run_git(workdir, &args, &probe.env()).await?;
    let staged = list_index(workdir, index).await?;
    let ignore_case = staged.ignore_case;
    let dir = workdir.to_path_buf();
    let in_the_way = tokio::task::spawn_blocking(move || {
        let staged_ids = LazyCell::new(|| file_ids(&dir, &staged));
        let mut in_the_way = HashSet::new();
        let mut entries = changed.split('\0');
        // 每一项是「:旧模式 新模式 … 状态」，后面跟着路径
        while let (Some(meta), Some(restored)) = (entries.next(), entries.next()) {
            let Some(path) = occupant(&dir, restored).filter(|path| !staged.contains(path)) else {
                continue;
            };
            let full = dir.join(&path);
            // 嵌套的仓库只要目录还在，恢复时就不会去动它
            let same_repo = meta.trim_start_matches(':').starts_with(GITLINK) && path == restored && is_dir(&full);
            let saved = || file_id(&full).is_some_and(|id| staged_ids.contains(&id));
            if same_repo || is_empty_dir(&full) || saved() {
                continue;
            }
            let inside_repo = with_parents(&path).skip(1).any(|parent| dir.join(parent).join(".git").exists());
            if inside_repo || contains_repo(&full) {
                bail!("{path} 那里有独立的 Git 仓库，其中的内容无法存进快照，请先自行处理");
            }
            in_the_way.insert(path);
        }
        Ok(in_the_way)
    })
    .await??;
    if in_the_way.is_empty() {
        return Ok(());
    }

    // 可能有成千上万个，命令行放不下，写进文件里交给 git
    let list = PathspecFile::new(&in_the_way, ignore_case)?;
    let from_file = format!("--pathspec-from-file={}", list.0.display());
    let args = ["add", "-f", &from_file, "--pathspec-file-nul"];
    run_git(workdir, &args, &index.env())
        .await
        .context("有被忽略的文件会被覆盖，又无法存进快照，请先自行处理")?;

    // 命令成功不等于都加进去了，要逐个确认
    let saved = list_index(workdir, index).await?.with_parents();
    if let Some(path) = in_the_way.iter().find(|path| !saved.contains(path)) {
        bail!("{path} 会被覆盖，又无法存进快照，请先自行处理");
    }
    Ok(())
}

/// 是目录，而不是指向目录的符号链接
fn is_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

/// 目录里（包括各级子目录）一个文件都没有
fn is_empty_dir(path: &Path) -> bool {
    is_dir(path)
        && std::fs::read_dir(path)
            .is_ok_and(|mut entries| entries.all(|entry| entry.is_ok_and(|entry| is_empty_dir(&entry.path()))))
}

/// 里面（包括各级子目录）有没有独立的 Git 仓库，哪怕是已经损坏的
fn contains_repo(path: &Path) -> bool {
    is_dir(path)
        && std::fs::read_dir(path).is_ok_and(|entries| {
            entries.flatten().any(|entry| entry.file_name() == ".git" || contains_repo(&entry.path()))
        })
}

/// 往 `path` 写文件会顶掉工作区里的什么：它自己，或者占了它某一级上级目录位置的文件。
/// 那里什么都没有时返回 None
fn occupant(workdir: &Path, path: &str) -> Option<String> {
    let ends = path.match_indices('/').map(|(at, _)| at).chain([path.len()]);
    for end in ends {
        match std::fs::symlink_metadata(workdir.join(&path[..end])) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Some(path[..end].to_string()),
            Err(_) => return None,
        }
    }
    Some(path.to_string())
}

/// 用 NUL 分隔的一份路径清单，用完即删
struct PathspecFile(PathBuf);

impl PathspecFile {
    fn new(paths: &HashSet<String>, ignore_case: bool) -> Result<Self> {
        let file = Self(std::env::temp_dir().join(format!("agent-orch-paths-{}", Uuid::new_v4())));
        // 文件名里的 * 和 [ 不是通配符；只差大小写的，Git 默认不当成同一个
        let magic = if ignore_case { ":(literal,icase)" } else { ":(literal)" };
        let list: Vec<String> = paths.iter().map(|path| format!("{magic}{path}")).collect();
        std::fs::write(&file.0, list.join("\0"))?;
        Ok(file)
    }
}

impl Drop for PathspecFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 删掉这些文件，以及因此变空的目录。有删不掉的也会接着删其余的，最后一起报告
fn remove_files(workdir: &Path, paths: &[String]) -> Result<()> {
    let mut failed = Vec::new();
    for path in paths {
        match std::fs::remove_file(workdir.join(path)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                failed.push(format!("{path}（{e}）"));
                continue;
            }
            _ => {}
        }
        // 目录里还有别的东西时 remove_dir 会失败，到此为止
        for parent in with_parents(path).skip(1) {
            if std::fs::remove_dir(workdir.join(parent)).is_err() {
                break;
            }
        }
    }
    if !failed.is_empty() {
        bail!("文件已恢复，但有 {} 个后来新建的文件删不掉：{}", failed.len(), failed.join("、"));
    }
    Ok(())
}

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// 移除 Worktree 之前调用：里面有没提交的改动就存成快照，返回快照的引用。
///
/// 没有要保存的东西（目录已经不在、没有改动）时返回 `None`；存不下来时报错，调用方不能再删目录。
/// 被 .gitignore 忽略的文件不在快照里。
pub async fn backup_worktree(worktree: &Path) -> Result<Option<String>> {
    // 不是能用的 Git 目录（比如原仓库被挪走了）时存不了，但 remove_worktree 也不会去删它
    if !is_git_repo(worktree).await {
        return Ok(None);
    }
    // 两个选项都要显式给出：用户的 Git 配置可能让 status 不报告新文件或子模块里的改动
    let status = run_git(
        worktree,
        &["status", "--porcelain=v2", "-z", "-uall", "--ignore-submodules=none"],
        &[],
    )
    .await?;
    if status.is_empty() {
        return Ok(None);
    }
    // 对嵌套的仓库，快照只会记下一个提交号，里面的文件并没有存进来
    let nested = changed_nested_repos(&status);
    if !nested.is_empty() {
        bail!(
            "{} 里有独立的 Git 仓库（{}），其中的改动无法存进快照，请先自行处理",
            worktree.display(),
            nested.join("、")
        );
    }

    let index = TempIndex::new(worktree).await;
    // 目录名就是任务 id，带上开头一段（和分支名一致）方便辨认，也避免同时移除多个任务时重名
    let name = worktree.file_name().unwrap_or_default().to_string_lossy();
    let short_id: String = name.chars().take(8).collect();
    let backup_ref = format!("{BACKUP_REF_PREFIX}{}-{short_id}", unix_millis());
    snapshot_worktree(
        worktree,
        &index,
        &backup_ref,
        &format!("agent-orch backup before removing worktree {name}"),
    )
    .await?;
    Ok(Some(backup_ref))
}

/// 从 `git status --porcelain=v2 -z -uall` 的输出里找出有改动的嵌套仓库：
/// 有改动的子模块，以及直接放在工作区里的另一个仓库。
fn changed_nested_repos(status: &str) -> Vec<&str> {
    let mut nested = Vec::new();
    let mut entries = status.split('\0');
    while let Some(entry) = entries.next() {
        // -uall 会把普通目录展开成文件，仍以 / 结尾的只有嵌套仓库
        if let Some(path) = entry.strip_prefix("? ") {
            if path.ends_with('/') {
                nested.push(path);
            }
            continue;
        }
        // 路径之前的字段数是固定的，路径本身可能带空格
        let fields_before_path = match entry.split(' ').next() {
            Some("1") => 8,
            Some("2") => {
                // 重命名的条目后面还跟着一项原路径
                entries.next();
                9
            }
            Some("u") => 10,
            _ => continue,
        };
        let mut fields = entry.splitn(fields_before_path + 1, ' ');
        // 第三个字段是子模块状态：N... 不是子模块，S 后面三位依次是新提交、改动、新文件
        let submodule = fields.nth(2).unwrap_or_default();
        if submodule.starts_with('S') && submodule != "S..." {
            nested.extend(fields.last());
        }
    }
    nested
}

/// 删掉 Worktree 目录和它在仓库里的登记，不管里面有没有改动；要先 [`backup_worktree`]。
/// 分支和上面的提交会保留。
pub async fn remove_worktree(repo_root: &Path, worktree: &Path) -> Result<()> {
    let path = worktree.to_string_lossy();
    run_git(repo_root, &["worktree", "remove", "--force", &path], &[]).await?;
    Ok(())
}

/// 每个文件最多带回多少行内容；更长的只带开头，行数统计不受影响
const MAX_FILE_LINES: usize = 2000;
/// 一次返回的内容总行数上限，超出后的文件只列出、不带内容
const MAX_TOTAL_LINES: usize = 30_000;
/// 未跟踪文件超过这个大小就不读内容了
const MAX_UNTRACKED_BYTES: u64 = 4 * 1024 * 1024;
/// 最多列出多少个未跟踪文件（防止没被忽略的依赖目录把界面撑爆）
const MAX_UNTRACKED_FILES: usize = 2000;

/// 工作区相对最近一次提交的全部改动：已跟踪文件的 diff，加上未跟踪的新文件。
pub async fn get_working_diff(workdir: &Path) -> Result<(Vec<DiffFile>, String)> {
    if !is_git_repo(workdir).await {
        return Ok((Vec::new(), DIFF_NOT_A_REPO.into()));
    }

    let has_head = run_git(workdir, &["rev-parse", "--verify", "HEAD"], &[])
        .await
        .is_ok();

    let raw_diff = if has_head {
        run_git(workdir, &["diff", "HEAD", "--unified=3", "--no-color"], &[])
            .await
            .unwrap_or_default()
    } else {
        run_git(workdir, &["diff", "--unified=3", "--no-color"], &[])
            .await
            .unwrap_or_default()
    };
    // -uall：未跟踪的目录要展开成里面的每个文件；-z：路径原样输出，不加引号转义
    let status = run_git(workdir, &["status", "--porcelain", "-z", "-uall"], &[])
        .await
        .unwrap_or_default();

    Ok(finish_diff(workdir, &raw_diff, &status).await)
}

/// 工作区相对某个提交（或检查点）的全部改动。
///
/// 和 [`get_working_diff`] 不同，这里不看用户的暂存区：检查点里包含当时还没 `git add`
/// 的文件，拿真实索引去比会把它们误报成「已删除」。所以用一份填成 `base` 的临时索引来比。
pub async fn get_diff_since(workdir: &Path, base: &str) -> Result<(Vec<DiffFile>, String)> {
    if !is_git_repo(workdir).await {
        return Ok((Vec::new(), DIFF_NOT_A_REPO.into()));
    }
    run_git(workdir, &["rev-parse", "--verify", base], &[]).await?;

    let index = TempIndex::new(workdir).await;
    let env = index.env();
    // 不带 -u：只改临时索引，不碰工作区
    run_git(workdir, &["read-tree", "--reset", base], &env).await?;
    let raw_diff = run_git(workdir, &["diff", "--unified=3", "--no-color"], &env)
        .await
        .unwrap_or_default();
    let status = run_git(workdir, &["status", "--porcelain", "-z", "-uall"], &env)
        .await
        .unwrap_or_default();

    Ok(finish_diff(workdir, &raw_diff, &status).await)
}

/// 当前分支是从哪个提交分出来的：和主分支的共同祖先。找不到主分支时返回 `None`。
pub async fn branch_base(workdir: &Path) -> Option<String> {
    run_git(workdir, &["rev-parse", "--verify", "HEAD"], &[])
        .await
        .ok()?;
    let mut candidates = Vec::new();
    // 远端声明的默认分支最可靠
    if let Ok(remote_head) = run_git(
        workdir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        &[],
    )
    .await
    {
        candidates.push(remote_head);
    }
    candidates.extend(["origin/main", "origin/master", "main", "master"].map(String::from));
    for candidate in candidates {
        if let Ok(base) = run_git(workdir, &["merge-base", "HEAD", &candidate], &[]).await {
            if !base.is_empty() {
                return Some(base);
            }
        }
    }
    None
}

/// 把 `git diff` 和 `git status` 的输出整理成文件列表：补上未跟踪的新文件、排序、按上限截断。
async fn finish_diff(workdir: &Path, raw_diff: &str, status: &str) -> (Vec<DiffFile>, String) {
    let mut files = parse_unified_diff(raw_diff);

    for rel_path in untracked_paths(status)
        .into_iter()
        .take(MAX_UNTRACKED_FILES)
    {
        if files.iter().any(|f| f.path == rel_path) {
            continue;
        }
        if let Some(file) = read_untracked_file(workdir, rel_path).await {
            files.push(file);
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));

    // 行数统计保持完整，带回的内容按单文件和总量两道上限截断
    let mut budget = MAX_TOTAL_LINES;
    for file in &mut files {
        let keep = file.lines.len().min(MAX_FILE_LINES).min(budget);
        if keep < file.lines.len() {
            file.lines.truncate(keep);
            file.truncated = true;
        }
        budget -= keep;
    }

    let total_add: usize = files.iter().map(|f| f.additions).sum();
    let total_del: usize = files.iter().map(|f| f.deletions).sum();
    let summary = format!("{} files (+{total_add} / -{total_del})", files.len());
    (files, summary)
}

/// 从 `git status --porcelain -z` 的输出里取出未跟踪文件的路径
fn untracked_paths(status: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut entries = status.split('\0');
    while let Some(entry) = entries.next() {
        if let Some(path) = entry.strip_prefix("?? ") {
            paths.push(path.to_string());
        } else if entry.starts_with('R') || entry.starts_with('C') {
            // 重命名/复制的条目后面还跟着一项原路径，不是独立的状态行
            entries.next();
        }
    }
    paths
}

/// 把一个未跟踪文件当作「整份都是新增」读出来。目录、符号链接等不是普通文件的忽略。
async fn read_untracked_file(workdir: &Path, rel_path: String) -> Option<DiffFile> {
    let full_path = workdir.join(&rel_path);
    let meta = tokio::fs::symlink_metadata(&full_path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = DiffFile {
        path: rel_path,
        status: "untracked".into(),
        additions: 0,
        deletions: 0,
        lines: Vec::new(),
        binary: false,
        truncated: false,
    };
    if meta.len() > MAX_UNTRACKED_BYTES {
        file.truncated = true;
        return Some(file);
    }
    let bytes = tokio::fs::read(&full_path).await.ok()?;
    // 与 git 的判断一致：开头一段里有 NUL 字节就当二进制
    let probe = &bytes[..bytes.len().min(8000)];
    let text = match String::from_utf8(bytes.clone()) {
        Ok(text) if !probe.contains(&0) => text,
        _ => {
            file.binary = true;
            return Some(file);
        }
    };
    file.additions = text.lines().count();
    file.lines = text
        .lines()
        // 多留一行，让调用方看得出内容被截断了
        .take(MAX_FILE_LINES + 1)
        .map(|l| DiffLine {
            kind: DiffLineKind::Added,
            content: format!("+{l}"),
        })
        .collect();
    Some(file)
}

fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files = Vec::new();
    let mut current: Option<DiffFile> = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(done) = current.take() {
                files.push(done);
            }
            let path = rest.split(" b/").nth(1).unwrap_or(rest).to_string();
            current = Some(DiffFile {
                path,
                status: "modified".into(),
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
                binary: false,
                truncated: false,
            });
            continue;
        }

        let Some(ref mut file) = current else {
            continue;
        };

        if line.starts_with("new file mode") {
            file.status = "added".into();
        } else if line.starts_with("deleted file mode") {
            file.status = "deleted".into();
        } else if line.starts_with("rename to ") {
            file.status = "renamed".into();
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.binary = true;
        } else if line.starts_with("index ")
            || line.starts_with("similarity index ")
            || line.starts_with("rename from ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("\\ No newline")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            continue;
        } else if line.starts_with("@@") {
            file.lines.push(DiffLine {
                kind: DiffLineKind::Header,
                content: line.to_string(),
            });
        } else if line.starts_with('+') {
            file.additions += 1;
            file.lines.push(DiffLine {
                kind: DiffLineKind::Added,
                content: line.to_string(),
            });
        } else if line.starts_with('-') {
            file.deletions += 1;
            file.lines.push(DiffLine {
                kind: DiffLineKind::Deleted,
                content: line.to_string(),
            });
        } else {
            file.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                content: line.to_string(),
            });
        }
    }

    if let Some(done) = current {
        files.push(done);
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn git(dir: &Path, args: &[&str]) {
        let mut full = vec!["-c", "user.name=test", "-c", "user.email=test@example.invalid"];
        full.extend_from_slice(args);
        run_git(dir, &full, &[]).await.unwrap();
    }

    #[test]
    fn untracked_paths_are_read_from_nul_separated_status() {
        let status = " M changed.rs\0?? new dir/a b.txt\0R  renamed.rs\0?? not-a-status-line\0?? 中文.md\0";
        assert_eq!(untracked_paths(status), ["new dir/a b.txt", "中文.md"]);
    }

    #[tokio::test]
    async fn working_diff_lists_every_change_including_untracked_dirs_and_binaries() {
        let dir = std::env::temp_dir().join(format!("orch-git-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        git(&dir, &["init", "-q"]).await;
        std::fs::write(dir.join("src/keep.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        std::fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        git(&dir, &["add", "."]).await;
        git(&dir, &["commit", "-q", "-m", "init"]).await;

        // 改一个、删一个、加一个新目录（含带空格的名字）、一个二进制、一个超长文件
        std::fs::write(dir.join("src/keep.rs"), "fn a() {}\nfn c() {}\n").unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        std::fs::create_dir_all(dir.join("new dir/deep")).unwrap();
        std::fs::write(dir.join("new dir/deep/a b.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("blob.bin"), [0u8, 159, 146, 150]).unwrap();
        let long: String = (0..MAX_FILE_LINES + 500).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("long.txt"), long).unwrap();

        let (files, summary) = get_working_diff(&dir).await.unwrap();
        let by_path = |path: &str| files.iter().find(|f| f.path == path).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["blob.bin", "gone.txt", "long.txt", "new dir/deep/a b.txt", "src/keep.rs"]
        );

        let changed = by_path("src/keep.rs");
        assert_eq!((changed.status.as_str(), changed.additions, changed.deletions), ("modified", 1, 1));
        assert!(changed.lines.iter().any(|l| l.kind == DiffLineKind::Header));

        let gone = by_path("gone.txt");
        assert_eq!((gone.status.as_str(), gone.additions, gone.deletions), ("deleted", 0, 1));

        let nested = by_path("new dir/deep/a b.txt");
        assert_eq!((nested.status.as_str(), nested.additions), ("untracked", 2));
        assert_eq!(nested.lines[1].content, "+two");

        let blob = by_path("blob.bin");
        assert!(blob.binary && blob.lines.is_empty() && blob.additions == 0);

        // 超长文件：行数是完整的，内容只带开头
        let long = by_path("long.txt");
        assert_eq!(long.additions, MAX_FILE_LINES + 500);
        assert_eq!(long.lines.len(), MAX_FILE_LINES);
        assert!(long.truncated && !changed.truncated);

        assert_eq!(summary, format!("5 files (+{} / -2)", MAX_FILE_LINES + 500 + 2 + 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 一个有一次提交的仓库：`tracked.txt` 已提交，`loose.txt` 从没 `git add` 过
    async fn repo_with_a_loose_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orch-git-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]).await;
        std::fs::write(dir.join("tracked.txt"), "one\n").unwrap();
        git(&dir, &["add", "."]).await;
        git(&dir, &["commit", "-q", "-m", "init"]).await;
        std::fs::write(dir.join("loose.txt"), "loose\n").unwrap();
        dir
    }

    fn summary_of(files: &[DiffFile]) -> Vec<(&str, &str, usize, usize)> {
        files
            .iter()
            .map(|f| (f.path.as_str(), f.status.as_str(), f.additions, f.deletions))
            .collect()
    }

    #[tokio::test]
    async fn diff_since_a_checkpoint_only_shows_what_changed_afterwards() {
        let dir = repo_with_a_loose_file("since").await;
        std::fs::write(dir.join("doomed.txt"), "bye\n").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();

        // 检查点之后什么都没动：没提交的 loose.txt 不算这一轮的改动
        let (files, _) = get_diff_since(&dir, &checkpoint).await.unwrap();
        assert!(files.is_empty(), "{:?}", summary_of(&files));
        // 而相对最近一次提交，它们是未提交的新文件
        let (files, _) = get_working_diff(&dir).await.unwrap();
        assert_eq!(files.len(), 2);

        std::fs::write(dir.join("tracked.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("loose.txt"), "tight\n").unwrap();
        std::fs::write(dir.join("fresh.txt"), "new\n").unwrap();
        std::fs::remove_file(dir.join("doomed.txt")).unwrap();
        let (files, summary) = get_diff_since(&dir, &checkpoint).await.unwrap();
        assert_eq!(
            summary_of(&files),
            [
                ("doomed.txt", "deleted", 0, 1),
                ("fresh.txt", "untracked", 1, 0),
                ("loose.txt", "modified", 1, 1),
                ("tracked.txt", "modified", 1, 0),
            ]
        );
        assert_eq!(summary, "4 files (+3 / -2)");

        // 只是看一眼改动，用户的暂存区没被动过
        assert_eq!(run_git(&dir, &["diff", "--cached", "--name-only"], &[]).await.unwrap(), "");
        assert!(get_diff_since(&dir, "refs/agent-orch/checkpoints/missing").await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn branch_changes_cover_commits_and_uncommitted_edits_since_main() {
        let dir = repo_with_a_loose_file("branch").await;
        // 还在主分支上：没有分出去，分支改动就是未提交的改动
        let base = branch_base(&dir).await.unwrap();
        assert_eq!(base, run_git(&dir, &["rev-parse", "HEAD"], &[]).await.unwrap());

        git(&dir, &["checkout", "-q", "-b", "feature"]).await;
        std::fs::write(dir.join("committed.txt"), "on the branch\n").unwrap();
        git(&dir, &["add", "committed.txt"]).await;
        git(&dir, &["commit", "-q", "-m", "branch work"]).await;
        std::fs::write(dir.join("tracked.txt"), "one\nedited\n").unwrap();

        assert_eq!(branch_base(&dir).await.unwrap(), base);
        let (files, _) = get_diff_since(&dir, &base).await.unwrap();
        assert_eq!(
            summary_of(&files),
            [
                ("committed.txt", "untracked", 1, 0),
                ("loose.txt", "untracked", 1, 0),
                ("tracked.txt", "modified", 1, 0),
            ]
        );
        // 未提交的改动里没有已经提交到分支上的那个文件
        let (files, _) = get_working_diff(&dir).await.unwrap();
        assert_eq!(files.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_backs_up_the_current_files_and_leaves_the_staging_area_alone() {
        let dir = repo_with_a_loose_file("rewind").await;
        std::fs::write(dir.join("staged.txt"), "staged by the user\n").unwrap();
        git(&dir, &["add", "staged.txt"]).await;
        std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out.bin"), "artifact").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        let untouched_mtime = std::fs::metadata(dir.join("staged.txt")).unwrap().modified().unwrap();

        // 检查点之后：改了两个文件、删了一个、又新建了一个
        std::fs::write(dir.join("tracked.txt"), "one\nlater work\n").unwrap();
        std::fs::write(dir.join("loose.txt"), "rewritten\n").unwrap();
        std::fs::remove_file(dir.join(".gitignore")).unwrap();
        std::fs::create_dir_all(dir.join("later")).unwrap();
        std::fs::write(dir.join("later/new.txt"), "made after the checkpoint\n").unwrap();

        let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert!(backup.starts_with(BACKUP_REF_PREFIX));

        // 工作区回到检查点时的样子，之后新建的文件没了，被忽略的构建产物不受影响
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read("tracked.txt"), "one\n");
        assert_eq!(read("loose.txt"), "loose\n");
        assert_eq!(read(".gitignore"), "build/\n");
        assert!(!dir.join("later").exists());
        assert_eq!(read("build/out.bin"), "artifact");
        // 没变过的文件不重写（否则整个项目都要重新编译）
        assert_eq!(
            std::fs::metadata(dir.join("staged.txt")).unwrap().modified().unwrap(),
            untouched_mtime
        );

        // 回退丢掉的东西都能从备份里找回来
        let show = |path: &'static str| {
            let spec = format!("{backup}:{path}");
            let dir = dir.clone();
            async move { run_git(&dir, &["show", &spec], &[]).await.unwrap() }
        };
        assert_eq!(show("tracked.txt").await, "one\nlater work");
        assert_eq!(show("loose.txt").await, "rewritten");
        assert_eq!(show("later/new.txt").await, "made after the checkpoint");

        // 用户暂存的内容还在暂存区，没有多也没有少
        assert_eq!(
            run_git(&dir, &["diff", "--cached", "--name-only"], &[]).await.unwrap(),
            "staged.txt"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_never_loses_a_file_that_is_not_in_the_backup() {
        let dir = repo_with_a_loose_file("ignored").await;
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(".gitignore", "dist/\n");
        write("notes.txt", "old notes\n");
        write("cache", "a file for now\n");
        write("conf/a.txt", "a\n");
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();

        // 之后才加进 .gitignore 的：新建的两个，检查点里就有的 notes.txt，
        // 还有换了类型的——原来的文件成了目录，原来的目录成了文件
        write(".gitignore", "dist/\n.env\ndata/\nnotes.txt\ncache\nconf\n");
        write(".env", "SECRET=1\n");
        write("data/local.db", "rows\n");
        write("notes.txt", "new notes\n");
        std::fs::remove_file(dir.join("cache")).unwrap();
        write("cache/deep/blob", "cached\n");
        std::fs::remove_dir_all(dir.join("conf")).unwrap();
        write("conf", "now a file\n");
        write("later/deep/new file.txt", "agent work\n");

        let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        // 检查点不认识、备份里也没有的，原样留着
        assert_eq!(read(".env"), "SECRET=1\n");
        assert_eq!(read("data/local.db"), "rows\n");
        // 检查点里有的，恢复成当时的样子；之后新建的清掉，连同空目录
        assert_eq!(read(".gitignore"), "dist/\n");
        assert_eq!(read("notes.txt"), "old notes\n");
        assert_eq!(read("cache"), "a file for now\n");
        assert_eq!(read("conf/a.txt"), "a\n");
        assert!(!dir.join("later").exists());

        // 被覆盖和清掉的全都能从备份里取回
        for (path, text) in [
            ("notes.txt", "new notes"),
            ("cache/deep/blob", "cached"),
            ("conf", "now a file"),
            ("later/deep/new file.txt", "agent work"),
        ] {
            let spec = format!("{backup}:{path}");
            assert_eq!(run_git(&dir, &["show", &spec], &[]).await.unwrap(), text, "{path}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_a_project_in_a_subfolder_leaves_the_rest_of_the_repo_alone() {
        let repo = repo_with_a_loose_file("sub").await;
        let app = repo.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("main.rs"), "one\n").unwrap();
        let checkpoint = create_checkpoint(&app, "turn-1").await.unwrap().unwrap();
        std::fs::write(app.join("main.rs"), "two\n").unwrap();
        std::fs::write(app.join("extra.rs"), "extra\n").unwrap();
        std::fs::write(repo.join("outside.txt"), "not this project\n").unwrap();

        let backup = restore_checkpoint(&app, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(app.join("main.rs")).unwrap(), "one\n");
        assert!(!app.join("extra.rs").exists());
        assert!(repo.join("outside.txt").exists());
        let spec = format!("{backup}:app/extra.rs");
        assert_eq!(run_git(&repo, &["show", &spec], &[]).await.unwrap(), "extra");
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[tokio::test]
    async fn rewinding_refuses_to_replace_a_nested_repo_it_cannot_back_up() {
        let dir = repo_with_a_loose_file("nested-rewind").await;
        std::fs::write(dir.join("vendor"), "a file for now\n").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        std::fs::remove_file(dir.join("vendor")).unwrap();
        let inner = dir.join("vendor");
        std::fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q"]).await;
        std::fs::write(inner.join("work.txt"), "work\n").unwrap();
        git(&inner, &["add", "."]).await;
        git(&inner, &["commit", "-q", "-m", "inner"]).await;
        std::fs::write(dir.join("tracked.txt"), "later\n").unwrap();

        let err = format!("{:#}", restore_checkpoint(&dir, &checkpoint).await.unwrap_err());
        assert!(err.contains("vendor"), "{err}");
        // 什么都还没动
        assert!(inner.join("work.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "later\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 把一个已有的目录变成独立的仓库，里面的文件都提交进去
    async fn make_repo(dir: &Path) {
        git(dir, &["init", "-q"]).await;
        git(dir, &["add", "."]).await;
        git(dir, &["commit", "-q", "-m", "inner"]).await;
    }

    #[tokio::test]
    async fn a_folder_that_became_its_own_repo_is_only_in_the_way_if_it_changed() {
        for ignored in [false, true] {
            let dir = repo_with_a_loose_file("split-out").await;
            let lib = dir.join("lib");
            std::fs::create_dir_all(&lib).unwrap();
            std::fs::write(lib.join("a.txt"), "a\n").unwrap();
            let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
            make_repo(&lib).await;
            if ignored {
                std::fs::write(dir.join(".gitignore"), "lib/\n").unwrap();
            }

            // 里面的文件和检查点一样：不妨碍回退，仓库也还在
            std::fs::write(dir.join("tracked.txt"), "later\n").unwrap();
            restore_checkpoint(&dir, &checkpoint).await.unwrap();
            assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "one\n");
            assert!(lib.join(".git").exists());

            // 改过了：快照存不下，也就不能覆盖
            if ignored {
                std::fs::write(dir.join(".gitignore"), "lib/\n").unwrap();
            }
            std::fs::write(lib.join("a.txt"), "uncommitted\n").unwrap();
            std::fs::write(dir.join("tracked.txt"), "later\n").unwrap();
            let err = format!("{:#}", restore_checkpoint(&dir, &checkpoint).await.unwrap_err());
            assert!(err.contains("lib/a.txt") && err.contains("独立的 Git 仓库"), "{err}");
            assert_eq!(std::fs::read_to_string(lib.join("a.txt")).unwrap(), "uncommitted\n");
            assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "later\n");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn rewinding_backs_up_a_file_that_replaced_a_nested_repo() {
        let dir = repo_with_a_loose_file("was-a-repo").await;
        let vendor = dir.join("vendor");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::write(vendor.join("a.txt"), "a\n").unwrap();
        make_repo(&vendor).await;
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();

        // 还是原来的仓库，只是里面有了新改动：恢复时不动它
        std::fs::write(vendor.join("a.txt"), "edited\n").unwrap();
        restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(vendor.join("a.txt")).unwrap(), "edited\n");

        // 换成了被忽略的文件，或者指向别处的链接：恢复时会被一个空目录顶掉，所以要先进备份
        let elsewhere = dir.join("loose dir");
        std::fs::create_dir_all(&elsewhere).unwrap();
        for replace in [
            &(|| std::fs::write(&vendor, "precious\n")) as &dyn Fn() -> std::io::Result<()>,
            #[cfg(unix)]
            &|| std::os::unix::fs::symlink(&elsewhere, &vendor),
        ] {
            std::fs::remove_dir_all(&vendor).unwrap();
            replace().unwrap();
            std::fs::write(dir.join(".gitignore"), "vendor\n").unwrap();
            let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();
            let saved = run_git(&dir, &["show", &format!("{backup}:vendor")], &[]).await.unwrap();
            assert!(saved == "precious" || saved == elsewhere.to_string_lossy(), "{saved}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_understands_names_that_only_differ_in_case() {
        let dir = repo_with_a_loose_file("case").await;
        if !dir.join("TRACKED.TXT").exists() {
            return; // 文件系统区分大小写，没有这个问题
        }
        std::fs::write(dir.join("BUILD"), "a file for now\n").unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/a.txt"), "a\n").unwrap();
        git(&dir, &["add", "docs"]).await;
        git(&dir, &["commit", "-q", "-m", "docs"]).await;
        // 磁盘上的写法和 Git 记的不一样
        std::fs::rename(dir.join("docs"), dir.join("Docs")).unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();

        std::fs::write(dir.join("Docs/new.txt"), "new\n").unwrap();
        std::fs::remove_file(dir.join("BUILD")).unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out.bin"), "precious\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
        let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();

        assert!(!dir.join("Docs/new.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("Docs/a.txt")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(dir.join("BUILD")).unwrap(), "a file for now\n");
        let saved = run_git(&dir, &["ls-tree", "-r", "--name-only", &backup], &[]).await.unwrap();
        assert!(saved.contains("docs/new.txt") && saved.contains("build/out.bin"), "{saved}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_keeps_edits_git_was_told_to_overlook() {
        let dir = repo_with_a_loose_file("overlooked").await;
        // 文件多了以后 Git 会换一种方式检查文件变没变，那时也不能漏掉
        std::fs::create_dir_all(dir.join("many")).unwrap();
        for i in 0..1100 {
            std::fs::write(dir.join(format!("many/{i}")), "").unwrap();
        }
        git(&dir, &["add", "many"]).await;
        git(&dir, &["commit", "-q", "-m", "many"]).await;
        let conf = dir.join("tracked.txt");
        git(&dir, &["update-index", "--assume-unchanged", "tracked.txt"]).await;
        std::fs::write(&conf, "mine\n").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        std::fs::write(dir.join("loose.txt"), "later\n").unwrap();
        restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "mine\n");
        assert_eq!(std::fs::read_to_string(dir.join("loose.txt")).unwrap(), "loose\n");

        // 之后又改过：恢复成检查点时的，新的在备份里
        std::fs::write(&conf, "mine, edited\n").unwrap();
        let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "mine\n");
        let spec = format!("{backup}:tracked.txt");
        assert_eq!(run_git(&dir, &["show", &spec], &[]).await.unwrap(), "mine, edited");
        // 用户自己的标记没有被去掉
        assert_eq!(run_git(&dir, &["ls-files", "-v", "tracked.txt"], &[]).await.unwrap(), "h tracked.txt");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_works_in_the_middle_of_a_merge_conflict() {
        let dir = repo_with_a_loose_file("conflict").await;
        let before = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        git(&dir, &["checkout", "-q", "-b", "side"]).await;
        std::fs::write(dir.join("tracked.txt"), "side\n").unwrap();
        git(&dir, &["commit", "-qam", "side"]).await;
        git(&dir, &["checkout", "-q", "-"]).await;
        std::fs::write(dir.join("tracked.txt"), "main\n").unwrap();
        git(&dir, &["commit", "-qam", "main"]).await;
        let merge = std::process::Command::new("git").arg("-C").arg(&dir).args(["merge", "-q", "side"]).output();
        assert!(!merge.unwrap().status.success());

        let conflict = std::fs::read_to_string(dir.join("tracked.txt")).unwrap();
        assert!(conflict.contains("<<<<<<<"));
        let during = create_checkpoint(&dir, "turn-2").await.unwrap().unwrap();
        std::fs::write(dir.join("tracked.txt"), "resolved\n").unwrap();
        assert!(finish_turn(&dir, &during, "turn-2").await.unwrap().is_some());
        restore_checkpoint(&dir, &during).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), conflict);
        restore_checkpoint(&dir, &before).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("tracked.txt")).unwrap(), "one\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rewinding_brings_files_back_even_if_nothing_is_left() {
        let dir = std::env::temp_dir().join(format!("orch-diff-empty-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("b")).unwrap();
        git(&dir, &["init", "-q"]).await;
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("b/c.txt"), "c\n").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        std::fs::remove_dir_all(dir.join("b")).unwrap();
        restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("b/c.txt")).unwrap(), "c\n");

        // 文件的位置上现在是个空文件夹：没有可丢的，不妨碍回退
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        std::fs::create_dir_all(dir.join("a.txt/empty")).unwrap();
        restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");

        // 换行符按检查点时的规则写，不受后来加的 .gitattributes 影响
        std::fs::write(dir.join(".gitattributes"), "* text eol=crlf\n").unwrap();
        std::fs::write(dir.join("a.txt"), "later\n").unwrap();
        restore_checkpoint(&dir, &checkpoint).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
        assert!(!dir.join(".gitattributes").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_file_renamed_only_in_case_is_not_mistaken_for_a_new_one() {
        // Git 只认识 ASCII 字母的大小写；关掉 ignorecase 后连这个也不认
        for (old, new, ignore_case) in [
            ("Button.tsx", "button.tsx", "true"),
            ("Button.tsx", "button.tsx", "false"),
            ("É.txt", "é.txt", "true"),
        ] {
            for tracked in [false, true] {
                for text in ["same\n", "edited\n"] {
                    let dir = repo_with_a_loose_file("rename-case").await;
                    git(&dir, &["config", "core.ignorecase", ignore_case]).await;
                    std::fs::write(dir.join(old), "same\n").unwrap();
                    if tracked {
                        git(&dir, &["add", old]).await;
                        git(&dir, &["commit", "-q", "-m", "old"]).await;
                    }
                    let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
                    std::fs::rename(dir.join(old), dir.join(new)).unwrap();
                    std::fs::write(dir.join(new), text).unwrap();
                    let backup = restore_checkpoint(&dir, &checkpoint).await.unwrap();

                    let case = format!("{old} -> {new}, ignorecase={ignore_case}, tracked={tracked}, {text:?}");
                    assert_eq!(std::fs::read_to_string(dir.join(old)).unwrap(), "same\n", "{case}");
                    let saved = run_git(&dir, &["grep", "-h", "-e", "same", "-e", "edited", &backup], &[]).await;
                    assert!(saved.unwrap().contains(text.trim()), "{case}");
                    std::fs::remove_dir_all(&dir).unwrap();
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_file_that_cannot_be_removed_does_not_keep_the_others() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = repo_with_a_loose_file("locked").await;
        std::fs::create_dir_all(dir.join("locked")).unwrap();
        std::fs::write(dir.join("locked/a"), "a\n").unwrap();
        let checkpoint = create_checkpoint(&dir, "turn-1").await.unwrap().unwrap();
        std::fs::write(dir.join("locked/new"), "new\n").unwrap();
        std::fs::write(dir.join("zz"), "new\n").unwrap();
        let lock = |mode| {
            std::fs::set_permissions(dir.join("locked"), std::fs::Permissions::from_mode(mode)).unwrap()
        };
        lock(0o555);
        let err = format!("{:#}", restore_checkpoint(&dir, &checkpoint).await.unwrap_err());
        lock(0o755);
        assert!(err.contains("locked/new") && !err.contains("zz"), "{err}");
        assert!(err.contains(BACKUP_REF_PREFIX), "{err}");
        assert!(!dir.join("zz").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 在 `repo` 上开一个 Worktree，返回 (数据目录, Worktree 目录)
    async fn worktree_of(repo: &Path) -> (PathBuf, PathBuf) {
        let data_dir = std::env::temp_dir().join(format!("orch-data-{}", Uuid::new_v4()));
        let worktree = create_worktree(repo, &data_dir, "abcd1234-task").await.unwrap();
        (data_dir, worktree)
    }

    #[tokio::test]
    async fn uncommitted_work_in_a_worktree_survives_its_removal() {
        let repo = repo_with_a_loose_file("wt").await;
        let (data_dir, wt) = worktree_of(&repo).await;
        // 刚建好、什么都没改：没有要备份的
        assert_eq!(backup_worktree(&wt).await.unwrap(), None);

        // 用户让 status 不显示新文件，也不能因此漏掉它们
        git(&repo, &["config", "status.showUntrackedFiles", "no"]).await;
        std::fs::create_dir_all(wt.join("new dir")).unwrap();
        std::fs::write(wt.join("new dir/a b.txt"), "brand new\n").unwrap();
        let only_new = backup_worktree(&wt).await.unwrap().unwrap();
        assert!(only_new.starts_with(BACKUP_REF_PREFIX) && only_new.ends_with("-abcd1234"));

        std::fs::write(wt.join("tracked.txt"), "one\nedited\n").unwrap();
        let backup = backup_worktree(&wt).await.unwrap().unwrap();
        remove_worktree(&repo, &wt).await.unwrap();
        assert!(!wt.exists());

        // 目录没了，内容能从原仓库里取回来，分支也还在
        let show = |path: &str| {
            let spec = format!("{backup}:{path}");
            let repo = repo.clone();
            async move { run_git(&repo, &["show", &spec], &[]).await.unwrap() }
        };
        assert_eq!(show("new dir/a b.txt").await, "brand new");
        assert_eq!(show("tracked.txt").await, "one\nedited");
        run_git(&repo, &["rev-parse", "--verify", "agent-orch/abcd1234"], &[]).await.unwrap();
        // 主工作区不受影响
        assert_eq!(std::fs::read_to_string(repo.join("loose.txt")).unwrap(), "loose\n");

        // 目录已经不在了：没有可备份的，也不算出错
        assert_eq!(backup_worktree(&wt).await.unwrap(), None);
        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::remove_dir_all(&data_dir).unwrap();
    }

    #[tokio::test]
    async fn a_repo_nested_in_a_worktree_is_reported_instead_of_half_saved() {
        let repo = repo_with_a_loose_file("nested").await;
        let (data_dir, wt) = worktree_of(&repo).await;
        let inner = wt.join("inner repo");
        std::fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q"]).await;
        std::fs::write(inner.join("work.txt"), "work\n").unwrap();
        git(&inner, &["add", "."]).await;
        git(&inner, &["commit", "-q", "-m", "inner"]).await;

        let err = backup_worktree(&wt).await.unwrap_err().to_string();
        assert!(err.contains("inner repo/"), "{err}");
        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::remove_dir_all(&data_dir).unwrap();
    }

    #[test]
    fn nested_repos_are_told_apart_from_ordinary_changes() {
        let oid = "1794def1a89a2ba3fc7f35bb8c7f2a83d0b7684f";
        let status = [
            format!("1 .M N... 100644 100644 100644 {oid} {oid} plain file.txt"),
            format!("1 .M S.M. 160000 160000 160000 {oid} {oid} my sub"),
            format!("1 A. S... 000000 160000 160000 {oid} {oid} clean-sub"),
            format!("2 R. N... 100644 100644 100644 {oid} {oid} R100 new name"),
            "? original/".into(),
            "? loose file".into(),
            "? cloned repo/".into(),
        ]
        .join("\0");
        assert_eq!(changed_nested_repos(&status), ["my sub", "cloned repo/"]);
        assert!(changed_nested_repos("").is_empty());
    }
}
