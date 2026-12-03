// services/ingest_pipeline.rs — ingest 编排 pipeline

// ── Task 2 主流程 imports ──
use crate::{AppError, AppState};
use crate::services::ingest_queue::{self, IngestJob, IngestJobResult};
use crate::services::llm_stream::{self, ChatMessage, ChatOpts, StreamChatProvider};
use sqlx::Row;

// ── 共用模型 ──

#[derive(Debug, Clone)]
struct ParsedBlock {
    path: String, title: Option<String>, content: String,
    frontmatter: serde_json::Value, page_type: String,
    sources: serde_json::Value, images: serde_json::Value,
}

#[derive(Debug, Clone)]
pub(crate) struct WikiPageInsert {
    pub(crate) path: String,
    pub(crate) title: Option<String>,
    pub(crate) content: String,
    pub(crate) frontmatter: serde_json::Value,
    pub(crate) page_type: String,
    pub(crate) sources: serde_json::Value,
    pub(crate) images: serde_json::Value,
}

/// process_source_path 的产出：解析出的 pages + 用于 mark_file_ingested 的元数据。
/// 元数据上浮到 run_ingest_job，确保只在 wiki_pages 成功落库后才标记文件已摄入
/// （避免 mark 成功但 upsert 失败 → 下次因 hash 命中被永久跳过的漏页问题）。
#[derive(Debug)]
struct ProcessedSource {
    pages: Vec<WikiPageInsert>,
    reviews: Vec<crate::services::review::ParsedReview>,
    content_hash: String,
    file_size: i64,
    file_type: String,
    /// r2 处方 E：本源被降级为纯文本的不可解析链接数（0 = 无降级）。
    /// 归并段据此往 job result.warnings 追加一条计数（计划 §1.E：观测不 fail）。
    link_downgrades: usize,
    /// FILE 块加固（2026-09-08 试点批裁定）：落块前剥离的管线脚手架工件数
    /// （畸形 END 分隔符行 / 混入正文的 ---REVIEW: 段）。归并段据此上浮 warnings。
    scaffold_strips: usize,
}

// ── 纯函数 ──

/// 估算 token 数（粗糙：字符数 / 4，对齐桌面端 simple token estimator）。
fn estimate_tokens(text: &str) -> usize { text.chars().count() / 4 }

// ── W3（m3-impl-review）：ingest 语言规则提为 project 级配置 ──
// zh-batch（32b7395a）把「输出简体中文」硬编码进共享 prompt 与 reserved 三模板，
// 本 server 所有项目的摄取都被迫中文。现改为：projects.ingest_language（迁移 017，
// NULL = 不注入语言指令 = 原英文中性行为）驱动 prompt 注入 + reserved 模板分流。

/// LANGUAGE RULE 注入文本。Some(language) → 指令段（语言值原样内插，路径/frontmatter
/// 键/type 枚举保持英文）；None → 空串（{{LANGUAGE_RULE}} 占位符抹除）。
pub(crate) fn language_rule_text(language: Option<&str>) -> String {
    match language {
        None => String::new(),
        Some(language) => format!(
            "LANGUAGE RULE (mandatory): All human-readable output text \
             (titles, descriptions, body, review text) MUST be in {language}. \
             Keep paths/frontmatter keys/type enums in English. Proper nouns, brand \
             names, and well-known acronyms (e.g. TKT, TBLT, IELTS) may stay in \
             their original form."
        ),
    }
}

/// 把 prompt 模板里的 {{LANGUAGE_RULE}} 占位符替换为注入文本（None → 空串）。
/// 占位符必须被替换而非残留（测试断言无 `{{` 残留）。
pub(crate) fn render_prompt(template: &str, language: Option<&str>) -> String {
    template.replace("{{LANGUAGE_RULE}}", &language_rule_text(language))
}

/// step1 prompt（含占位符渲染）。抽为独立函数供 prompt 注入单测。
pub(crate) fn step1_prompt(language: Option<&str>) -> String {
    render_prompt(include_str!("prompts/step1_analyze.txt"), language)
}

/// step2 prompt（含占位符渲染 + 始终注入的 W2 path slug 约束段——后者写在 .txt 模板
/// 本体，非语言规则，普适生效）。
pub(crate) fn step2_prompt(language: Option<&str>) -> String {
    render_prompt(include_str!("prompts/step2_generate.txt"), language)
}

/// reserved 三模板的语言分流：language 含「中文/Chinese/zh」（大小写不敏感）→ 中文
/// 文案（现行为）；None 或其他语言 → 英文文案（zh-batch 前的原文恢复为代码内常量）。
fn is_chinese_language(language: Option<&str>) -> bool {
    match language {
        None => false,
        Some(language) => {
            let lower = language.to_lowercase();
            lower.contains("中文") || lower.contains("chinese") || lower.contains("zh")
        }
    }
}

/// 双语文案分流：中文语言 → zh，否则（None/英文/其他）→ en。
fn localized<'a>(language: Option<&str>, zh: &'a str, en: &'a str) -> &'a str {
    if is_chinese_language(language) { zh } else { en }
}
/// 长文档分块：按段落边界（\n\n）拆，每 chunk ≤ context_budget。
/// context_budget = LlmConfig.context_size - 8000（预留 prompt 开销）。
/// 若某段落 > context_budget，按句子边界（。.!?）硬拆。
fn chunk_document(text: &str, context_budget: usize) -> Vec<String> {
    if estimate_tokens(text) <= context_budget {
        return vec![text.to_string()];
    }
    let paragraphs: Vec<&str> = text.split("\n\n").collect();
    let mut chunks = vec![];
    let mut cur = String::new();
    for p in paragraphs {
        if estimate_tokens(&cur) + estimate_tokens(p) > context_budget && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
        }
        // 超长段落按句子硬拆（分隔符 . ? ! 。 ，不含 \n）
        if estimate_tokens(p) > context_budget {
            for sent in p.split_inclusive(['.', '?', '!', '。']) {
                if estimate_tokens(&cur) + estimate_tokens(sent) > context_budget && !cur.is_empty() {
                    chunks.push(std::mem::take(&mut cur));
                }
                cur.push_str(sent);
            }
        } else {
            cur.push_str(p);
            cur.push_str("\n\n");
        }
    }
    if !cur.is_empty() { chunks.push(cur); }
    chunks
}

/// W2（m3-impl-review 次级收编）：step2 生成的 FILE block path 确定性校验。
/// 合法形态 = ASCII slug：仅 `[a-z0-9]` 与 `-` `_` `/` `.`（拒绝中文/空格/大写等）。
/// 违规 path → 该页按解析失败处理（不入 blocks，warn 留痕）。transcripts/ 前缀路径
/// 本就是 ASCII slug 形态，照常通过——run_ingest_job 的 transcripts/ 对账守卫
/// （is_llm_generated_path）与计账逻辑不受影响。允许集全 ASCII，按字节判定即可
/// （UTF-8 多字节序列的每个字节都非允许集，必被拒绝）。
fn is_valid_wiki_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'/' | b'.'))
}

/// 命名空间单复数笔误归一（2026-10-15 entity/ 单数残根战役）：step2 曾一次性把
/// 7 个 entity 页写成 `entity/` 单数前缀——W2 字符集校验全字节合法即放行，而下游
/// 存量页注入/复用匹配（fetch_concept_entity_pairs）硬过滤 `concepts/% OR
/// entities/%`，错前缀页对所有后续摄取隐形（不复用、不被链，只进 index）。此处把
/// prompt 三前缀（step2_generate.txt）的单数形改写回复数形（warn 留痕，供批
/// warnings 逐条 grep），内容零丢失；`note/`→`notes/` 同理对称防御。
fn normalize_namespace_typo(path: &str) -> Option<String> {
    const SINGULARS: [(&str, &str); 3] =
        [("entity/", "entities/"), ("concept/", "concepts/"), ("note/", "notes/")];
    for (from, to) in SINGULARS {
        if let Some(rest) = path.strip_prefix(from) {
            return Some(format!("{to}{rest}"));
        }
    }
    None
}

/// parse_file_blocks 的落块口：path 先归一化命名空间单复数笔误，再过 W2 确定性
/// 校验，否则该页按解析失败处理（丢弃 + warn）。
fn push_validated_block(blocks: &mut Vec<ParsedBlock>, path: &str, content: &str) {
    let normalized = match normalize_namespace_typo(path) {
        Some(fixed) => {
            tracing::warn!(
                original = %path,
                normalized = %fixed,
                "step2 FILE block namespace typo normalized (singular -> plural)"
            );
            fixed
        }
        None => path.to_string(),
    };
    if is_valid_wiki_path(&normalized) {
        blocks.push(parse_single_block(&normalized, content));
    } else {
        tracing::warn!(
            path = %path,
            "step2 FILE block path is not an ASCII slug (W2), treating page as parse failure"
        );
    }
}

// ── r2 处方 E：生成后链接校验兜底（落块口、embed 批（实际 :1661 embed_and_store）
// 之前——process_source_path 内天然满足时序；未来任何 job 末端 pass 也必须在嵌批前）──

/// graph.rs normalize_stem 同语义：lowercase + ASCII 空格 → '-'（不折叠多空格）。
fn norm_server(s: &str) -> String {
    s.to_lowercase().replace(' ', "-")
}

/// graph.rs path_stem 同语义：最后一个 '/' 之后、".md" 之前。
fn stem_of(path: &str) -> &str {
    let last = path.rsplit('/').next().unwrap_or(path);
    last.trim_end_matches(".md")
}

/// 剥命名空间前缀（concepts/ entities/）——模块级 fn 避免闭包两处借用的生命周期纠缠。
fn strip_ns(p: &str) -> &str {
    p.trim_start_matches("concepts/").trim_start_matches("entities/")
}

/// 双索引（语义对齐 graph.rs）：stem 表重复取首个（path 人写重名常见，宁取首）；
/// title 表碰撞组整组排除（宁缺毋错——指向错页比红链更糟，graph.rs build_title_to_path 同款）。
struct LinkIndex {
    stems: std::collections::HashMap<String, String>,
    titles: std::collections::HashMap<String, String>,
}

/// pairs = (path, title)。current_pairs（本响应 FILE blocks 的真实 (path, title)）一并
/// 入索引——否则同响应内 [[新页标题]] 落库后本可经 title 表解析，却被假阳性降级（I3）。
fn build_link_index(pairs: &[(String, String)], current_pairs: &[(String, String)]) -> LinkIndex {
    let mut stems = std::collections::HashMap::new();
    // I3：本响应块以真实 (path, title) 入索引（空 title 会让 [[新页标题]] 假阳性降级）
    let mut all: Vec<(String, String)> = pairs.to_vec();
    all.extend(current_pairs.iter().cloned());
    for (path, _) in &all {
        stems.entry(norm_server(stem_of(path))).or_insert_with(|| path.clone());
    }
    let mut groups: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (path, title) in &all {
        if !title.trim().is_empty() {
            groups.entry(norm_server(title.trim())).or_default().push(path.clone());
        }
    }
    let titles = groups
        .into_iter()
        .filter(|(_, v)| v.len() == 1)
        .map(|(k, v)| (k, v[0].clone()))
        .collect();
    LinkIndex { stems, titles }
}

fn link_resolves(idx: &LinkIndex, target: &str) -> bool {
    let k = norm_server(target);
    idx.stems.contains_key(&k) || idx.titles.contains_key(&k)
}

const LINK_RE_STR: &str = r"\[\[([^\]|\n]+)(?:\|([^\]\n]+))?\]\]";

static LINK_RE: std::sync::LazyLock<regex_lite::Regex> =
    std::sync::LazyLock::new(|| regex_lite::Regex::new(LINK_RE_STR).expect("redlink regex"));

/// 不可解析链接降级纯文本（[[t|label]] → label；[[t]] → t），返回降级数。
/// 只降级不改写可解析链接；计数上浮 job warnings（观测不 fail）。
fn downgrade_unresolvable_links(pages: &mut [WikiPageInsert], idx: &LinkIndex) -> usize {
    let mut total = 0usize;
    for page in pages {
        total += downgrade_links_in_str(&mut page.content, idx);
    }
    total
}

/// 字符串级降级核心（生成路径与 merge 路径共用）。M1（实现评审）：code fence 内的
/// 链接是示例/转义展示，不参与降级——逐行扫描以 ``` 翻转围栏态（围栏内行原样保留）。
fn downgrade_links_in_str(content: &mut String, idx: &LinkIndex) -> usize {
    if !content.contains("[[") {
        return 0;
    }
    let re = &*LINK_RE;
    let mut downgraded = 0usize;
    let mut in_fence = false;
    let mut out_lines: Vec<String> = Vec::new();
    for line in content.split('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out_lines.push(line.to_string());
            continue;
        }
        if in_fence {
            out_lines.push(line.to_string());
            continue;
        }
        let new = re.replace_all(line, |caps: &regex_lite::Captures| {
            let target = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            if link_resolves(idx, target) {
                caps[0].to_string()
            } else {
                downgraded += 1;
                caps.get(2)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_else(|| target.to_string())
            }
        });
        out_lines.push(new.into_owned());
    }
    if downgraded > 0 {
        *content = out_lines.join("\n");
    }
    downgraded
}

/// FILE block 解析。移植桌面 parseFileBlocks，含 CommonMark code fence 感知。
/// 返回 (blocks, 剥离的管线脚手架工件数——畸形 END 分隔符行/混入的 REVIEW 段，
/// FILE 块加固 2026-09-08：模型偶发畸形分隔符（如 `---END FILE ---`）曾把
/// ---REVIEW: 脚手架整段吸进正文污染落库页，实证 concepts/table-retelling-strategy）。
fn parse_file_blocks(text: &str) -> (Vec<ParsedBlock>, usize) {
    let text = text.replace("\r\n", "\n");
    let mut blocks = vec![];
    let mut scaffold_strips = 0usize;
    let mut in_block = false;
    let mut cur_path = String::new();
    let mut cur_content = String::new();
    let mut in_fence = false;
    let mut fence_char = ' ';

    for line in text.lines() {
        let trimmed = line.trim();

        // Code fence track
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap();
            if !in_fence {
                in_fence = true;
                fence_char = ch;
            } else if ch == fence_char {
                in_fence = false;
            }
        }

        if !in_fence {
            if let Some(path) = trimmed.strip_prefix("---FILE: ")
                .and_then(|s| s.strip_suffix(" ---"))
            {
                if in_block && !cur_content.is_empty() {
                    flush_block(&mut blocks, &cur_path, &cur_content, &mut scaffold_strips);
                }
                cur_path = path.trim().to_string();
                cur_content.clear();
                in_block = true;
                continue;
            }
            if is_end_file_delimiter(trimmed) && in_block {
                flush_block(&mut blocks, &cur_path, &cur_content, &mut scaffold_strips);
                in_block = false;
                cur_content.clear();
                continue;
            }
        }

        if in_block {
            cur_content.push_str(line);
            cur_content.push('\n');
        }
    }
    if in_block && !cur_content.is_empty() {
        flush_block(&mut blocks, &cur_path, &cur_content, &mut scaffold_strips);
    }
    (blocks, scaffold_strips)
}

/// END 分隔符宽容匹配：`---END FILE---` 规范形，及模型偶发畸形（多余空格/破折号
/// 数量偏差/无尾连字符 `---END FILE`/大小写）。fence 内行不经过本判定
/// （parse_file_blocks 的 fence 轨道先行）。复验 #2 观察项：无尾连字符形态曾漏匹配。
fn is_end_file_delimiter(trimmed: &str) -> bool {
    static END_FILE_RE: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r"(?i)^\s*-{2,}\s*END\s+FILE\s*(?:-{2,})?\s*$").expect("end-file re")
    });
    END_FILE_RE.is_match(trimmed)
}

/// 落块前剥管线脚手架（防御纵深）：块内残留的 END 分隔符行与 ---REVIEW: …
/// ---END REVIEW--- 段（step2 偶发把 review 块写进 FILE 正文）一律剥离并计数。
/// fence 感知（M1 同理：围栏内是示例/转义展示，不参与剥离）。
fn flush_block(blocks: &mut Vec<ParsedBlock>, path: &str, content: &str, strips: &mut usize) {
    let mut n = 0usize;
    let mut out_lines: Vec<&str> = Vec::new();
    let mut in_review = false;
    let mut in_fence = false;
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out_lines.push(line);
            continue;
        }
        if in_fence {
            out_lines.push(line);
            continue;
        }
        if in_review {
            if trimmed.eq_ignore_ascii_case("---END REVIEW---") {
                in_review = false;
                n += 1;
            }
            continue;
        }
        if trimmed.starts_with("---REVIEW:") {
            in_review = true;
            continue;
        }
        if is_end_file_delimiter(trimmed) {
            n += 1;
            continue;
        }
        out_lines.push(line);
    }
    if in_review {
        n += 1; // 未闭合 REVIEW 段也计一次
    }
    let text: String = if n > 0 {
        out_lines.join("\n").trim_matches('\n').to_string()
    } else {
        content.to_string()
    };
    *strips += n;
    push_validated_block(blocks, path, &text);
}

fn parse_single_block(path: &str, content: &str) -> ParsedBlock {
    let (fm, body) = if let Some(pos) = content.find("\n---\n") {
        let fm_text = content[..pos].trim();
        let body = content[pos + 5..].to_string();  // skip \n---\n
        (fm_text, body)
    } else {
        ("", content.to_string())
    };
    let frontmatter: serde_json::Value = serde_yaml::from_str(fm).unwrap_or(serde_json::json!({}));
    let title = frontmatter["title"].as_str().map(String::from)
        .or_else(|| body.lines().next().and_then(|l| l.strip_prefix("# ").map(String::from)));
    let page_type = frontmatter["type"].as_str().unwrap_or("concept").to_string();
    let sources = frontmatter.get("sources").cloned().unwrap_or(serde_json::json!([]));
    let images = frontmatter.get("images").cloned().unwrap_or(serde_json::json!([]));
    ParsedBlock { path: path.into(), title, content: body, frontmatter, page_type, sources, images }
}

/// 多 chunk 分析合并。entities 去重 + connections concat + contradictions concat。
fn merge_analyses(analyses: &[serde_json::Value]) -> serde_json::Value {
    if analyses.is_empty() { return serde_json::json!({"entities":[],"connections":[],"contradictions":[]}); }
    if analyses.len() == 1 { return analyses[0].clone(); }

    let mut merged = analyses[0].clone();
    for analysis in &analyses[1..] {
        if let (Some(base), Some(next)) = (merged.as_object_mut(), analysis.as_object()) {
            // entities: by name dedup
            if let (Some(serde_json::Value::Array(b)), Some(serde_json::Value::Array(n))) = (base.get_mut("entities"), next.get("entities")) {
                let existing: std::collections::HashSet<String> = b.iter()
                    .filter_map(|e| e["name"].as_str().map(String::from)).collect();
                for e in n {
                    if let Some(name) = e["name"].as_str() {
                        if !existing.contains(name) { b.push(e.clone()); }
                    }
                }
            }
            // connections: concat
            if let (Some(serde_json::Value::Array(b)), Some(serde_json::Value::Array(n))) = (base.get_mut("connections"), next.get("connections")) {
                b.extend(n.clone());
            }
            // contradictions: concat
            if let (Some(serde_json::Value::Array(b)), Some(serde_json::Value::Array(n))) = (base.get_mut("contradictions"), next.get("contradictions")) {
                b.extend(n.clone());
            }
        }
    }
    merged
}

/// 同路径碰撞的处置模式（spec §1 多源累积合并）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollisionMode {
    /// 同源重生成：整页覆盖（现状语义），零 LLM 调用。
    Replace,
    /// 跨源碰撞：LLM 合并 + sources 并集。
    Merge,
}

/// sources JSONB → 去重集合（字符串数组语义；畸变元素忽略、重复元素去重）。
fn sources_set(v: &serde_json::Value) -> std::collections::BTreeSet<String> {
    v.as_array()
        .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// 碰撞判定（评审 I2 收紧）：仅「集合相等 且 incoming 恰为 {当前源}」判 Replace；
/// 多元素巧合相等（LLM 自由引用）走 Merge——最坏同内容融合，不丢数据。
///
/// F-B 阈值收紧（2026-09-14）：真膨胀判定——仅当 merged_len > combined_len
/// （100%，输出超过旧文+新文之和）且绝对量 merged_len > 20KB 才升 warning；
/// 其余（80-100% 或 <20KB）只进 merge_stats（F-A 结构化分流），不进 warnings。
fn merge_inflation_is_warning(merged_len: usize, combined_len: usize) -> bool {
    merged_len > combined_len && merged_len > 20_000
}

fn collision_mode(
    existing_sources: &serde_json::Value,
    incoming_sources: &serde_json::Value,
    current_source: &str,
) -> CollisionMode {
    let existing = sources_set(existing_sources);
    let incoming = sources_set(incoming_sources);
    let only_current = incoming.len() == 1 && incoming.contains(current_source);
    if existing == incoming && only_current {
        CollisionMode::Replace
    } else {
        CollisionMode::Merge
    }
}

/// sources 并集：existing 序在前、去重保序、当前 sp 强制尾插（评审 A-M4）。
fn union_sources(
    existing: &serde_json::Value,
    incoming: &serde_json::Value,
    current_source: &str,
) -> serde_json::Value {
    let mut out: Vec<String> = Vec::new();
    for src in [existing, incoming] {
        if let Some(arr) = src.as_array() {
            for x in arr {
                if let Some(s) = x.as_str() {
                    if !out.iter().any(|o| o == s) {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
    if !out.iter().any(|o| o == current_source) {
        out.push(current_source.to_string());
    }
    serde_json::json!(out)
}

/// sources 归因兜底（2026-09-10 Wendy/QC 双事故收口）：parse_single_block 直接采信
/// LLM frontmatter 的 sources，而 step2 模板示例逐字教 `sources: ["source.md"]`
/// （prompts/step2_generate.txt:8，评审 I3 定谳根因——示例已随根改 `[]`，本护栏
/// 退居兜底）→ 占位符/缺省坏值成批入库（全库 811 占位 + 305 空值，见
/// .superpowers/today-ingest-qc-2026-09-10/ §六）。
/// 本 helper 剥空串/占位项后尾部 union 真实源路径 sp（与 union_sources 的
/// tail-append 约定一致）。调用点：run_ingest_job 写循环（sp 在 scope 的唯一层，
/// 多源 job 每源页组用各自 sp——评审核验归因正确）+ merge 分支 union 之后（C1）；
/// 不得放进 upsert_wiki_page——review.rs 的空 sources 是设计内（审核台页无源文件）。
fn sanitize_sources(sources: &mut serde_json::Value, sp: &str) {
    let mut out: Vec<String> = sources
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .filter(|s| !s.is_empty() && *s != "source.md")
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if !out.iter().any(|o| o == sp) {
        out.push(sp.to_string());
    }
    *sources = serde_json::json!(out);
}

/// 护栏 v2（2026-09-12 ECE 批根因收口，评审两约束随行）：incoming sources 数组
/// 只保路径形态（`sources/`、`raw/` 前缀），返回 (kept, stripped)——非路径显示名
/// （如 `Everyone-Can-Use-English Ch03`）归 stripped，由调用方搬 frontmatter.citations
/// 出口（约束②：内容性引文如词典书引不丢弃，与收官「留档」政策一致）。空串/占位符
/// （source.md）无引文价值，直接丢弃（v1 语义）。
/// ⚠约束①：只滤 incoming、必须在 union 之前调用。merge 分支（C1）的 sanitize_sources
/// 作用于并集后数组（含存量页 I9 政策留守的书级引用/引文），严禁改挂本函数的
/// 全剥语义——否则每次合并都会静默清掉存量非路径条目。
fn sanitize_incoming_sources(sources: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let mut kept: Vec<String> = Vec::new();
    let mut stripped: Vec<String> = Vec::new();
    if let Some(arr) = sources.as_array() {
        for x in arr {
            if let Some(s) = x.as_str() {
                if s.is_empty() || s == "source.md" {
                    continue;
                }
                if s.starts_with("sources/") || s.starts_with("raw/") {
                    kept.push(s.to_string());
                } else {
                    stripped.push(s.to_string());
                }
            }
        }
    }
    (kept, stripped)
}

/// 护栏 v2 约束②出口：stripped 非路径条目并入 frontmatter.citations（去重保序、
/// 缺 citations 键则建、frontmatter 非对象则重建为对象）。stripped 空 no-op。
fn relocate_citations(frontmatter: &mut serde_json::Value, stripped: &[String]) {
    if stripped.is_empty() {
        return;
    }
    if !frontmatter.is_object() {
        *frontmatter = serde_json::json!({});
    }
    let obj = frontmatter.as_object_mut().expect("just normalized to object");
    let mut cur: Vec<String> = match obj.get("citations") {
        Some(serde_json::Value::Array(a)) => {
            a.iter().filter_map(|x| x.as_str().map(String::from)).collect()
        }
        // 签收条件①（S5 评审 §6.2）：citations 为非数组标量时 coerce 进数组保原值——
        // 旧实现 unwrap_or_default 会静默用 stripped 数组覆盖原值（静默丢失语义）
        Some(serde_json::Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(v @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_))) => vec![v.to_string()],
        _ => Vec::new(), // 缺键/null → 视为空
    };
    for s in stripped {
        if !cur.iter().any(|o| o == s) {
            cur.push(s.clone());
        }
    }
    obj.insert("citations".into(), serde_json::json!(cur));
}

/// R10（m3-impl-review 次级收编）：step1 merged 结果形状守卫——非对象直接报错
/// （走解析失败路径），不再放行进 step2。Task 6 r3 时仅跳过缓存写但仍流向 step2：
/// 非对象分析（"[]"/"null"/标量）进 step2 会基于空分析产出无效 wiki 页；宁可本次
/// source 失败（item_state=failed，由 resume/重试自愈），也不产出坏页。
fn merged_step1_result(
    project_id: i32,
    merged: serde_json::Value,
) -> Result<serde_json::Value, AppError> {
    if merged.is_object() {
        Ok(merged)
    } else {
        tracing::warn!(
            project_id,
            shape = type_of_value(&merged),
            "step1 merged result is not an object, failing this source (no step2)"
        );
        Err(AppError::LlmApiError(format!(
            "step1 merged result is not a JSON object (got {}), refusing to feed step2",
            type_of_value(&merged)
        )))
    }
}

/// 替换 text 里的原始图片相对路径为 media/{project_id}/ 前缀。
fn replace_image_paths(text: &str, project_id: i32, images: &[(String, Vec<u8>)]) -> String {
    let mut result = text.to_string();
    for (name, _data) in images {
        let old = format!("({})", name);
        let new = format!("(media/{}/{})", project_id, name);
        result = result.replace(&old, &new);
    }
    result
}

// ── 缓存层（redis step1 结果缓存 + PG ingested_files 内容 hash 去重）──

const CACHE_TTL: u64 = 7 * 24 * 3600;   // 7 天

/// 命中缓存返回 step1 分析 JSON；miss / redis 故障 / **缓存值为非对象**（Task 6 r3：
/// 旧版本可能已把 "[]"/"null" 形态写进缓存——非对象视同 miss，重跑真实分析）→ None。
async fn check_step1_cache(state: &AppState, content_hash: &str) -> Option<serde_json::Value> {
    let mut redis = state.redis.get().await.ok()?;
    let key = format!("ingest:cache:{}", content_hash);
    let cached: Option<String> = redis::cmd("GET")
        .arg(&key)
        .query_async(&mut *redis)
        .await
        .ok()?;
    cached
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.is_object())
}

/// 把 step1 分析结果序列化后写 redis，TTL 7 天。
/// 注意：AppError 无 From<serde_json::Error>，必须 map_err；
/// AppError 无 From<redis::RedisError>（只有 From<deadpool_redis::PoolError>），
/// query_async 错误也必须 map_err 到 InternalError。
async fn cache_step1_result(
    state: &AppState,
    content_hash: &str,
    result: &serde_json::Value,
) -> Result<(), AppError> {
    let mut redis = state.redis.get().await.map_err(AppError::from)?;
    let key = format!("ingest:cache:{}", content_hash);
    let json = serde_json::to_string(result)
        .map_err(|e| AppError::InternalError(format!("serialize cache: {}", e)))?;
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg(&json)
        .arg("EX")
        .arg(CACHE_TTL)
        .query_async(&mut *redis)
        .await
        .map_err(|e| AppError::InternalError(format!("redis SET: {}", e)))?;
    Ok(())
}

// ── 两步 LLM 调用（子系统 B provider 已就绪）──

/// step1 max_tokens 档位。原 12000 是首批 ingest 7/48 失败的根因（step1 JSON 截断）。
const STEP1_MAX_TOKENS: u32 = 32000;
/// 上下文超限时的降档档位（prompt+completion 超模型窗口 → 降 max_tokens 重试一次，不做无界重试）。
const STEP1_FALLBACK_MAX_TOKENS: u32 = 16000;

/// 判定 LlmError 是否为上下文超限（prompt+completion 超出模型窗口）。
/// 只匹配 LlmError::ApiError（HTTP 错误体）——主流 provider 的 context 超限均以
/// API 错误文案报告，例如：
///   - OpenAI/vLLM: "This model's maximum context length is 32768 tokens. However, ..."
///   - Anthropic:   "prompt is too long: 156213 tokens > 200000 maximum"
/// 大小写不敏感子串匹配："context"（覆盖 "maximum context length" / "context_length_exceeded"）、
/// "too long"、"max tokens"、"max_tokens"（OpenAI 兼容网关的下划线变体，如
/// "max_tokens is too large for this model"）。误报代价仅为一次无害的
/// 16000 降档重试，故取宽匹配。
fn is_context_limit_error(e: &crate::services::llm_stream::LlmError) -> bool {
    match e {
        crate::services::llm_stream::LlmError::ApiError { body, .. } => {
            let lower = body.to_lowercase();
            lower.contains("context")
                || lower.contains("too long")
                || lower.contains("max tokens")
                || lower.contains("max_tokens")
        }
        _ => false,
    }
}

/// step1 单次 LLM 调用封装：构造 messages/ChatOpts（max_tokens=STEP1_MAX_TOKENS），
/// 上下文超限时降档 STEP1_FALLBACK_MAX_TOKENS 重试一次（不做无界重试）。
/// 返回 (响应文本, usage, 实际生效的 max_tokens)——生效档位供调用方按真实上限判截断。
/// 抽为独立函数（provider 注入）以便对 ChatOpts / 重试语义做单元测试。
async fn step1_chat(
    provider: &dyn crate::services::llm_stream::StreamChatProvider,
    project_id: i32,
    system: &str,
    prompt: &str,
    text: &str,
) -> Result<(String, Option<(u32, u32)>, u32), AppError> {
    use crate::services::llm_stream::{ChatMessage, ChatOpts};
    let messages = vec![ChatMessage {
        role: "user".into(),
        content: format!("{}\n\n<document>\n{}\n</document>", prompt, text),
    }];
    let opts = ChatOpts {
        model: provider.model_name().into(),
        temperature: 0.3,
        max_tokens: STEP1_MAX_TOKENS,
        system_prompt: Some(system.into()),
        timeout_secs: None,
    };
    match provider.chat_to_string(messages.clone(), opts.clone()).await {
        Ok((response, usage)) => Ok((response, usage, STEP1_MAX_TOKENS)),
        Err(e) if is_context_limit_error(&e) => {
            tracing::warn!(project_id, "ingest step1 context limit, retry with max_tokens 16000");
            let mut retry_opts = opts;
            retry_opts.max_tokens = STEP1_FALLBACK_MAX_TOKENS;
            provider
                .chat_to_string(messages, retry_opts)
                .await
                .map(|(response, usage)| (response, usage, STEP1_FALLBACK_MAX_TOKENS))
                .map_err(|e| AppError::LlmApiError(format!("step1: {}", e)))
        }
        Err(e) => Err(AppError::LlmApiError(format!("step1: {}", e))),
    }
}

/// Step 1：分析单个 chunk → 结构化 JSON（entities / concepts / connections / contradictions）。
/// W3：`language` 来自 projects.ingest_language（None → prompt 不注入语言指令）。
async fn step1_analyze(
    state: &AppState,
    project_id: i32,
    text: &str,
    language: Option<&str>,
) -> Result<serde_json::Value, AppError> {
    let provider = crate::services::llm_stream::provider_for_project(state, project_id).await?;
    let prompt = step1_prompt(language);
    let system = "You analyze documents into structured knowledge for a personal wiki.";
    step1_analyze_via(&*provider, project_id, system, &prompt, text).await
}

/// step1 的 LLM 调用 + 宽容解析（provider 注入，便于对重试语义做单元测试——同 step1_chat 模式）。
/// 两次解析（直接 + fuzzy）均失败时自动重试一次完整 LLM 调用（瞬态模型输出兜底：
/// 本地 omlx 内存压力下可能提前 EOS 输出半截 JSON 且 finish_reason=stop，重发同样请求即恢复）。
/// 仅针对解析失败重试；LLM 传输错误沿用 step1_chat 既有语义（立即失败）。
async fn step1_analyze_via(
    provider: &dyn crate::services::llm_stream::StreamChatProvider,
    project_id: i32,
    system: &str,
    prompt: &str,
    text: &str,
) -> Result<serde_json::Value, AppError> {
    let (mut response, mut usage, mut effective_max_tokens) =
        step1_chat(provider, project_id, system, prompt, text).await?;
    // 末次直接解析的 serde 诊断（分类 + 行列）——错误信息升级（2026-08-23）：
    // 此前只留 80 字符 head，曾把"内容非法 JSON"误诊为"截断"。
    // v2（同日）：连带保留出错原文（response 或修复后文本）——line/col 定位 +
    // 行原文比 head/tail 更直接（line 122 col 21 实测一出即锁定非法字符）。
    let mut last_err: Option<serde_json::Error> = None;
    let mut last_err_text: Option<String> = None;
    // 末次失败"原因种类"（评审 Minor-2）：合法非对象时 serde 无错误可言——以
    // shape 记因并清掉上一轮的陈旧 parse 诊断，保证终错指向真实的最终失败原因。
    let mut last_shape: Option<&'static str> = None;
    let mut repair_fired = false;
    for attempt in 1..=2 {
        if attempt > 1 {
            // 评审 Minor-1：fired 每 attempt 复位——首轮修复介入失败、次轮纯解析
            // 失败时，终错若仍报 fired=true 会误导复盘。
            repair_fired = false;
            last_err = None;
            last_err_text = None;
            last_shape = None;
            tracing::warn!(project_id, "step1 parse failed, retrying once (transient model output)");
            let (r, u, m) = step1_chat(provider, project_id, system, prompt, text).await?;
            response = r;
            usage = u;
            effective_max_tokens = m;
        }
        if let Some((pt, ct)) = usage {
            tracing::info!(project_id, prompt_tokens = pt, completion_tokens = ct, "ingest step1 usage");
            if ct >= effective_max_tokens {
                tracing::warn!(project_id, "ingest step1 likely truncated (completion>=max_tokens)");
            }
        }
        // 宽容解析：先直接 from_str；失败则抠最外层 {...}（兼容 Qwen3 thinking 残留、
        // markdown fence、前导文字）。与 llm_stream 的 enable_thinking=false 双保险。
        // **形状校验（Task 6 r3）**：合法 JSON 但非对象（"[]"/"null"/标量——serde 能
        // 解析的形态）与解析失败同路径：不返回、走重试；绝不放行非对象进 step2 /
        // step1 缓存（一次放行 = 同 content-hash 永久污染）。
        // **修复层（2026-08-23）**：直接与 fuzzy 均败后，若响应字符串值内含裸控制
        // 字符（基础阶夜批 2 失败件根因——omlx 对特定内容确定性输出内容非法 JSON，
        // 与截断无关），转义后重跑两段解析，避免无谓的整次 LLM 重试。
        match serde_json::from_str::<serde_json::Value>(&response) {
            Ok(v) if v.is_object() => return Ok(v),
            Ok(v) => {
                let shape = type_of_value(&v);
                last_shape = Some(shape);
                last_err = None;
                last_err_text = None;
                tracing::warn!(
                    project_id,
                    "step1 JSON is not an object (got {}), treating as parse failure",
                    shape
                );
            }
            Err(e) => {
                last_err = Some(e);
                last_err_text = Some(response.clone());
                last_shape = None;
                if let Some(v) = extract_json_object(&response) {
                    tracing::warn!("step1: 直接 JSON 解析失败，fuzzy 提取兜底成功");
                    return Ok(v); // extract_json_object 只产出最外层 {...}，必为对象
                }
                if let Some(repaired) = repair_json_text(&response) {
                    repair_fired = true;
                    tracing::warn!(project_id, "step1: JSON 内容畸形（缺开引号/裸控制字符），修复层介入");
                    match serde_json::from_str::<serde_json::Value>(&repaired) {
                        Ok(v) if v.is_object() => {
                            tracing::warn!(project_id, "step1: 修复层（缺开引号/控制字符）直接解析成功");
                            return Ok(v);
                        }
                        Ok(v) => {
                            let shape = type_of_value(&v);
                            last_shape = Some(shape);
                            last_err = None;
                            last_err_text = None;
                            tracing::warn!(
                                project_id,
                                "step1: 修复后合法但仍非对象（{}），按解析失败处理",
                                shape
                            );
                        }
                        Err(e2) => {
                            last_err = Some(e2);
                            last_err_text = Some(repaired.clone());
                            last_shape = None;
                            if let Some(v) = extract_json_object(&repaired) {
                                tracing::warn!(project_id, "step1: 修复层（缺开引号/控制字符）fuzzy 提取成功");
                                return Ok(v);
                            }
                        }
                    }
                }
            }
        }
    }
    // 错误上下文（2026-08-23 升级）：head + tail + serde 定位 + 出错行原文。
    // head 曾致"截断"误诊——JSON 断在结尾才是截断，断在中间是内容非法。
    let head: String = response.chars().take(80).collect();
    let tail: String = response
        .chars()
        .skip(response.chars().count().saturating_sub(80))
        .collect();
    let (diag, line_text) = if let Some(shape) = last_shape {
        // 末次失败是"合法但非对象"（评审 Minor-2：以真实原因入错误上下文，
        // 不携带上一轮的陈旧 serde 定位）
        (format!("not an object (got {shape})"), String::new())
    } else {
        match (&last_err, last_err_text) {
            (Some(e), Some(t)) => {
                let snippet = e
                    .line()
                    .checked_sub(1)
                    .and_then(|i| t.lines().nth(i))
                    .map(|l| l.chars().take(160).collect::<String>())
                    .unwrap_or_default();
                (
                    format!("{:?} at line {} col {}", e.classify(), e.line(), e.column()),
                    snippet,
                )
            }
            _ => ("n/a".to_string(), String::new()),
        }
    };
    Err(AppError::LlmApiError(format!(
        "step1 JSON parse failed（无有效 JSON 对象，retried once + 控制字符修复层 fired={repair_fired}）| serde: {diag} | line_text: {line_text:?} | head: {head:?} | tail: {tail:?}",
    )))
}

/// serde_json::Value 的形状名（日志用：非对象拒绝时说明拿到的是 array/null/标量）。
fn type_of_value(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// 从文本抠出最外层 `{...}` 并解析。处理 Qwen3 thinking 链、```json fence、前导文字。
fn extract_json_object(s: &str) -> Option<serde_json::Value> {
    let bytes = s.as_bytes();
    let start = bytes.iter().position(|&b| b == b'{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if esc {
            esc = false;
            continue;
        }
        if b == b'\\' {
            esc = true;
            continue;
        }
        if b == b'"' {
            in_str = !in_str;
            continue;
        }
        if in_str {
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return serde_json::from_str(&s[start..=i]).ok();
            }
        }
    }
    None
}

/// 转义 JSON 字符串值内的裸控制字符（2026-08-23 基础阶夜批 2 失败件根因：
/// omlx 对特定内容确定性输出内容非法 JSON——字符串里嵌裸 \n/\t，serde 与
/// fuzzy 提取均死于内容而非截断）。状态机与 extract_json_object 同款（in_str /
/// esc），只处理字符串**内部**：字符串外的裸换行/制表本就是合法 JSON 空白，
/// 不动。已转义的 `\n`（反斜杠+n 两字符）自然穿透。返回 None = 无需修复。
fn repair_json_control_chars(s: &str) -> Option<String> {
    let mut in_str = false;
    let mut esc = false;
    let mut changed = false;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if in_str {
            if esc {
                esc = false;
                out.push(ch);
                continue;
            }
            match ch {
                '\\' => {
                    esc = true;
                    out.push(ch);
                }
                '"' => {
                    in_str = false;
                    out.push(ch);
                }
                '\n' => {
                    changed = true;
                    out.push_str("\\n");
                }
                '\r' => {
                    changed = true;
                    out.push_str("\\r");
                }
                '\t' => {
                    changed = true;
                    out.push_str("\\t");
                }
                '\u{8}' => {
                    changed = true;
                    out.push_str("\\b");
                }
                '\u{c}' => {
                    changed = true;
                    out.push_str("\\f");
                }
                c if (c as u32) < 0x20 => {
                    // 无标准短转义的其余控制字符（NUL/垂直制表等）：\u00XX 保留原字符
                    changed = true;
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                c => out.push(c),
            }
        } else if ch == '"' {
            in_str = true;
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    if changed { Some(out) } else { None }
}

/// 修复"值缺开引号"畸形（2026-08-23 line_text 实锤的第二类：omlx 输出
/// `"description":主要受外部奖励…",`——冒号后直接跟文本、闭合引号健在）。
/// 规则：值位置（结构态下 `:` / `,` / `[` 之后）的下一非空白字符若非合法
/// JSON 值起始（`"` `{` `[` `-` 数字 t/f/n）且非收尾 `}` `]`，则插入开引号、
/// 进入字符串态吃到模型已给的闭合引号。启发式只在本已非法的输入上触发，
/// 不可能破坏合法 JSON。先跑本修复（缺引号的值区间内可能还藏裸控制字符），
/// 再跑 repair_json_control_chars。
fn repair_json_missing_value_quotes(s: &str) -> Option<String> {
    let mut in_str = false;
    let mut esc = false;
    let mut expect_value = false;
    let mut changed = false;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if in_str {
            if esc {
                esc = false;
                out.push(ch);
                continue;
            }
            match ch {
                '\\' => esc = true,
                '"' => in_str = false,
                _ => {}
            }
            out.push(ch);
            continue;
        }
        // 结构位非法空白（NBSP/U+2028 等——合法 JSON 空白仅空格/\t/\n/\r）→
        // 归一化为空格（评审 Minor-5 覆盖扩展：值前导 NBSP 此前会让补引号
        // 落在 NBSP 之后仍非法）。只作用于结构态，串内合法不动。
        if ch.is_whitespace() && !matches!(ch, ' ' | '\t' | '\n' | '\r') {
            changed = true;
            out.push(' ');
            continue;
        }
        if expect_value && !ch.is_whitespace() {
            expect_value = false;
            let legal_value_start = matches!(ch, '"' | '{' | '[' | '-' | 't' | 'f' | 'n')
                || ch.is_ascii_digit();
            if !legal_value_start && ch != '}' && ch != ']' {
                // 值位置既非合法起始也非收尾 → 模型漏了开引号
                changed = true;
                out.push('"');
                in_str = true;
                out.push(ch);
                continue;
            }
            if ch == '}' || ch == ']' {
                // 尾逗号（评审 Minor-5 覆盖扩展）：`["a",]` / `{"a":1, }`——
                // 逗号紧邻收尾括号在本已非法的输入上才可能出现，剥掉它
                //（回看时跳过其间已归一/原生的结构空白）。
                let cut = out.trim_end().len();
                if out[..cut].ends_with(',') {
                    changed = true;
                    out.truncate(cut - 1);
                }
            }
        }
        match ch {
            ':' | ',' | '[' => expect_value = true,
            _ => {}
        }
        if ch == '"' {
            in_str = true;
        }
        out.push(ch);
    }
    if changed { Some(out) } else { None }
}

/// step1 修复层入口：缺开引号 → 裸控制字符 两段链式修复。
/// 返回 None = 两段均无需改动。
fn repair_json_text(s: &str) -> Option<String> {
    match repair_json_missing_value_quotes(s) {
        Some(passed) => repair_json_control_chars(&passed).or(Some(passed)),
        None => repair_json_control_chars(s),
    }
}

/// §2 清单 cap 与 context 预算联动（r2 处方 A 修订）：压缩分组格式实测 slug 均长
/// 25 字符 ≈ 6-7 token/条（评审 F3 token 实测：旧行式 2000 条 ≈19.5k token、压缩
/// ≈12.5k——同预算 2000→约 4300，×2 非 ×3）。clamp 上限改绑 concepts+entities 页面
/// 总数（r1 硬编码 2000 在 7831 页时覆盖率仅 25.5%、a-e 字母序头部偏置 1873 页）；
/// 页面总数封顶由 fetch_concept_entity_pairs 全量拉取后 take(cap) 自然完成
/// （本函数只管预算；M4 的 count 查询已随 I1 全量拉取废除）。
const TOKENS_PER_ENTRY_COMPRESSED: u32 = 7;

fn existing_paths_cap(context_size: u32) -> i64 {
    (((context_size.saturating_sub(8000)) / 4 / TOKENS_PER_ENTRY_COMPRESSED) as i64).max(1)
}

/// r2+I1 修订：job 级全量拉 (path, title)（~7.8k 行，零 API）——
/// ① 注入 base = 字母序预算切片（existing_paths_section 的 cap 语义不变）；
/// ② 选摘（related_existing_paths）对全量 stem ∪ norm(title) 双字段匹配——
///    只对字母序切片匹配会让 t-z 尾 1510 页（19.2%）结构性永不入选；
///    中文书名整类（LANGUAGE RULE 强制中文名）必须保留 CJK，title 救回主体
///    恰是中文标题页（1076 处）。
async fn fetch_concept_entity_pairs(state: &AppState, project_id: i32) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT path, COALESCE(title, '') FROM wiki_pages WHERE project_id = $1 \
         AND (path LIKE 'concepts/%' OR path LIKE 'entities/%') ORDER BY path",
    )
    .bind(project_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default()
}

/// 注入 base：字母序取预算 cap 条路径（pairs 已按 path 排序）。
fn base_paths_from_pairs(pairs: &[(String, String)], cap: usize) -> Vec<String> {
    pairs.iter().take(cap).map(|(p, _)| p.clone()).collect()
}

/// step2 清单注入段（r2 处方 A：命名空间分组逗号拼接——裸 slug 有 155 个
/// concepts/entities 共享 stem（accuracy、achievement-test…），无命名空间注入会让
/// 模型链错归属；分组格式比裸拼接仅多 ~24 字符）。空清单 → 空串；触顶 → 注明截断
/// （评审 I3 语义不变：cap 与 SQL LIMIT 同源）。
fn existing_paths_section(paths: &[String], cap: usize) -> String {
    if paths.is_empty() {
        return String::new();
    }
    // I2：注入裸 slug（不带 .md）——存量 58 页含 [[x.md]] 照抄形链接，来源即清单带后缀
    let concepts: Vec<&str> = paths.iter().filter(|p| p.starts_with("concepts/")).map(|p| strip_ns(p).trim_end_matches(".md")).collect();
    let entities: Vec<&str> = paths.iter().filter(|p| p.starts_with("entities/")).map(|p| strip_ns(p).trim_end_matches(".md")).collect();
    let note = if paths.len() >= cap {
        "\n(list truncated — only the first entries are shown)"
    } else {
        ""
    };
    let mut list = String::new();
    if !concepts.is_empty() {
        list.push_str("\nconcepts: ");
        list.push_str(&concepts.join(", "));
    }
    if !entities.is_empty() {
        list.push_str("\nentities: ");
        list.push_str(&entities.join(", "));
    }
    format!(
        "\n\n## Existing concept/entity pages\n\
         The following wiki pages already exist (namespace: slug, WITHOUT the .md extension). \
         When a page you generate describes the same concept as one of them, REUSE its exact \
         path (namespace + slug, never with .md) so knowledge accumulates on one page. \
         Only create a new path for genuinely new concepts.\n{}\n{}",
        list, note
    )
}

/// r2 处方 C：lesson transcript 页路径注入段（content-hashed 路径模型不可知——
/// 悬空分类里 lesson 形 225 实例全部源于此）。cap 防超大 job 撑爆预算；当前源恒列首位。
fn transcript_paths_section(source_paths: &[String], current: &str, cap: usize) -> String {
    // C2（实现评审）：真实 job 源前缀 = sources/transcripts/*（裸 transcripts/ 全库
    // 0 个 job）；注入用剥 sources/ 后的 wiki 页路径（页在 transcripts/<名>-<sha8>.md）。
    // M3：段头示例用形态占位——真实路径写死在 prompt 里会诱导模型链到该具体 lesson。
    // 注入裸 stem（末段去 .md、去命名空间）——服务端 stem 索引与处方 E 双索引都以此
    // 为键；全路径形态反而不可解析（stem 键不含命名空间）。
    let current_page = stem_of(current.strip_prefix("sources/").unwrap_or(current));
    let siblings: Vec<&str> = source_paths
        .iter()
        .filter_map(|p| p.strip_prefix("sources/"))
        .filter(|p| p.starts_with("transcripts/"))
        .map(|p| stem_of(p))
        .filter(|s| *s != current_page)
        .collect();
    // 无兄弟源（单源 job，M2）或兄弟过多挤占预算 → 不注入，宁缺毋滥
    if siblings.is_empty() || siblings.len() > cap.saturating_sub(1) {
        return String::new();
    }
    format!(
        "\n\n## Known lesson transcript pages (link a lesson ONLY via its exact slug, form: [[<transcript-slug>|<label>]])\n- {current_page}\n{}",
        siblings.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
    )
}

/// r2 处方 A（零 API 相关性选摘；I1 修订）：从 step1 分析 JSON 取概念/实体名，对
/// 全量 (path,title) 的 stem ∪ norm(title) 双字段匹配选「相关既有页」。清洗保留
/// CJK（LANGUAGE RULE 强制中文名——ASCII 清洗器把中文名整类丢掉是 I1 主因之一）；
/// 名字与字段都做空白→'-'归一后精确/包含匹配。逐名上限 40，选摘上限 cap。
/// 选摘名归一化：trim + lowercase + 空白折叠为 '-'（保留 CJK 与标点 —— 中文名是
/// title 救回主体；与 graph.rs norm_server 家族语义同族但更宽容，仅用于匹配）。
fn norm_name(s: &str) -> String {
    s.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join("-")
}

fn related_existing_paths(step1_json: &serde_json::Value, pairs: &[(String, String)], cap: usize) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for key in ["concepts", "entities"] {
        if let Some(list) = step1_json.get(key).and_then(|v| v.as_array()) {
            for item in list {
                if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                    let cleaned = norm_name(name);
                    if !cleaned.is_empty() {
                        names.push(cleaned);
                    }
                }
                if names.len() >= 40 {
                    break;
                }
            }
        }
        if names.len() >= 40 {
            break;
        }
    }
    if names.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (path, title) in pairs {
        let stem = norm_server(strip_ns(path));
        let t = norm_server(title.trim());
        let hit = names.iter().any(|n| {
            stem == *n || stem.contains(n.as_str()) || t == *n || t.contains(n.as_str())
        });
        if hit && seen.insert(path.clone()) {
            out.push(path.clone());
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// base（字母序预算表）+ neighbors（本源相关页）合并去重，neighbors 优先、base 补位，
/// 截到 cap（预算不因合并膨胀）。
fn merge_paths(base: &[String], neighbors: &[String], cap: usize) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(cap);
    for p in neighbors.iter().chain(base.iter()) {
        if seen.insert(p.clone()) {
            out.push(p.clone());
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// Step 2：基于 step1 分析 JSON + 原文，生成 FILE blocks 形式的 wiki 页面。
/// W3：`language` 来自 projects.ingest_language（None → prompt 不注入语言指令，
/// path slug 约束等普适段始终在模板本体）。
async fn step2_generate(
    state: &AppState,
    project_id: i32,
    original_text: &str,
    step1_json: &serde_json::Value,
    language: Option<&str>,
    existing_paths: &[String],
    existing_paths_cap: usize,
    transcript_paths: &[String],
    source_path: &str,
) -> Result<String, AppError> {
    let provider = llm_stream::provider_for_project(state, project_id).await?;
    let prompt = step2_prompt(language);
    let system = "You generate wiki pages. Output each page as a FILE block.";
    step2_generate_via(
        &*provider,
        system,
        &prompt,
        original_text,
        step1_json,
        existing_paths,
        existing_paths_cap,
        transcript_paths,
        source_path,
    )
    .await
}

/// step2 的 LLM 调用（provider 注入，与 step1_analyze_via 同模式——prompt 注入单测
/// 用 ScriptedProvider 捕获实际收到的 prompt 文本）。r2：增 transcript_paths 注入段
/// （处方 C——lesson 路径结构上不可知，sha8 悬空形态的结构性解）。
#[allow(clippy::too_many_arguments)]
async fn step2_generate_via(
    provider: &dyn llm_stream::StreamChatProvider,
    system: &str,
    prompt: &str,
    original_text: &str,
    step1_json: &serde_json::Value,
    existing_paths: &[String],
    existing_paths_cap: usize,
    transcript_paths: &[String],
    source_path: &str,
) -> Result<String, AppError> {
    // 【编译陷阱】AppError 无 From<serde_json::Error>，必须 map_err。
    let analysis = serde_json::to_string_pretty(step1_json)
        .map_err(|e| AppError::InternalError(format!("serialize step1: {}", e)))?;
    let mut content = format!(
        "{}{}\n\n<analysis>\n{}\n</analysis>\n\n<source>\n{}\n</source>",
        prompt,
        existing_paths_section(existing_paths, existing_paths_cap),
        analysis,
        original_text
    );
    // 处方 C 注入段独立追加（transcript_paths_section 空清单 → 无附加），不侵入
    // existing_paths_section 纯函数单测的既有断言面。
    if !transcript_paths.is_empty() {
        content.push_str(&transcript_paths_section(transcript_paths, source_path, 300));
    }
    let messages = vec![ChatMessage { role: "user".into(), content }];
    let opts = ChatOpts {
        model: provider.model_name().into(),
        temperature: 0.5,
        max_tokens: 16000,
        system_prompt: Some(system.into()),
        timeout_secs: None,
    };
    let (response, _) = provider
        .chat_to_string(messages, opts)
        .await
        .map_err(|e| AppError::LlmApiError(format!("step2: {}", e)))?;
    Ok(response)
}

/// step4 merge prompt（含占位符渲染）。抽为独立函数供 prompt 注入单测。
pub(crate) fn merge_prompt(language: Option<&str>) -> String {
    render_prompt(include_str!("prompts/step4_merge.txt"), language)
}

/// 页面合并 LLM 调用（provider 注入，同 step2_generate_via 模式）。
/// 截断防线（评审 C1）：completion_tokens >= max_tokens → Err，调用方走整页回退
/// Replace——截断半截 markdown 落库后，下轮 merge 会把残页当 existing，
/// 累积内容不可恢复丢失。空输出（strip_thinking 后）同样 Err。
async fn merge_pages_via(
    provider: &dyn llm_stream::StreamChatProvider,
    language: Option<&str>,
    source_path: &str,
    existing_content: &str,
    incoming_content: &str,
) -> Result<String, AppError> {
    const MERGE_MAX_TOKENS: u32 = 8000;
    let prompt = merge_prompt(language);
    let system = "You merge two versions of a wiki page into one consolidated version.";
    let user = format!(
        "{prompt}\n\nIncoming source: {source_path}\n\n\
         <existing>\n{existing_content}\n</existing>\n\n\
         <incoming>\n{incoming_content}\n</incoming>"
    );
    let messages = vec![ChatMessage { role: "user".into(), content: user }];
    let opts = ChatOpts {
        model: provider.model_name().into(),
        temperature: 0.3,
        max_tokens: MERGE_MAX_TOKENS,
        system_prompt: Some(system.into()),
        timeout_secs: None,
    };
    let (response, usage) = provider
        .chat_to_string(messages, opts)
        .await
        .map_err(|e| AppError::LlmApiError(format!("merge page: {}", e)))?;
    if let Some((_, ct)) = usage {
        if ct >= MERGE_MAX_TOKENS {
            return Err(AppError::LlmApiError(format!(
                "merge output likely truncated (completion {} >= max {})",
                ct, MERGE_MAX_TOKENS
            )));
        }
    }
    let cleaned = crate::services::research::synthesize::strip_thinking(&response);
    if cleaned.trim().is_empty() {
        return Err(AppError::LlmApiError("merge output empty after strip_thinking".into()));
    }
    Ok(cleaned)
}

struct IngestedFileStatus {
    content_hash: String,
    file_size: i64,
}

/// 查询文件是否已摄入。返回 None 表示未摄入或 DB 错误（容错，按未摄入处理）。
async fn check_ingested_file(
    state: &AppState,
    project_id: i32,
    original_path: &str,
    _content_hash: &str,
    _file_size: i64,
) -> Option<IngestedFileStatus> {
    let row = sqlx::query(
        "SELECT content_hash, file_size FROM ingested_files \
         WHERE project_id = $1 AND original_path = $2",
    )
    .bind(project_id)
    .bind(original_path)
    .fetch_optional(&state.db)
    .await
    .ok()??;
    Some(IngestedFileStatus {
        content_hash: row.get("content_hash"),
        file_size: row.get("file_size"),
    })
}

/// upsert ingested_files 记录（UNIQUE(project_id, original_path)）。
async fn mark_file_ingested(
    state: &AppState,
    project_id: i32,
    original_path: &str,
    content_hash: &str,
    file_size: i64,
    file_type: &str,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO ingested_files (project_id, original_path, content_hash, file_type, file_size) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (project_id, original_path) DO UPDATE SET \
           content_hash = EXCLUDED.content_hash, file_type = EXCLUDED.file_type, \
           file_size = EXCLUDED.file_size, ingested_at = NOW()",
    )
    .bind(project_id)
    .bind(original_path)
    .bind(content_hash)
    .bind(file_type)
    .bind(file_size)
    .execute(&state.db)
    .await?;
    Ok(())
}

// ── 主流程（A/B stub 版）──

/// LLM 生成页路径守卫（Task 2 / spec §3.2-⑤ 防御）：path 是否落入 transcripts/ 命名空间。
/// transcripts/ 前缀页由 transcriber CLI 写入（创建即嵌入），ingest step2 的 LLM 生成页
/// 禁止写入该前缀——upsert 是 ON CONFLICT DO UPDATE，LLM 输出撞名即覆写 CLI 转写页。
fn is_llm_generated_path(path: &str) -> bool {
    path.starts_with("transcripts/")
}

/// step2 LLM 可写命名空间白名单（2026-10-15 entity/ 单数残根战役）：prompt
/// （step2_generate.txt）明示 concepts/…、entities/…、notes/… 三前缀；其余
/// 前缀（裸 slug、examples/、wiki/、归一化漏网的编造目录等）一律 GuardSkipped——
/// 计账语义与 transcripts/ 守卫一致（计入 pages_written、不算失败、source 照常
/// mark ingested，resume 不必重跑），warn 逐条留痕待人工/下轮处置。
fn is_llm_writable_namespace(path: &str) -> bool {
    path.starts_with("concepts/") || path.starts_with("entities/") || path.starts_with("notes/")
}

/// upsert 循环单页写入结果——run_ingest_job 的计账模型（fold_page_write_outcomes 的输入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageWriteOutcome {
    /// transcripts/ 命名空间守卫跳过（spec §3.2-⑤）：未写入，计账上视为已处理。
    GuardSkipped,
    /// upsert 成功落库。
    Upserted,
    /// upsert 失败。
    UpsertFailed,
}

/// 折叠单页写入结果 → (pages_written, all_upserted)。纯函数抽出，供单测覆盖计账联动。
/// item 失败条件是 `pages_written == 0 && pages_to_write > 0`——守卫跳过必须计入
/// pages_written，否则"唯一生成页撞 transcripts/ 前缀"的源会被误标 failed；
/// 同时守卫跳过不算 upsert 失败（all_upserted 保持 true → mark_file_ingested /
/// review 插入照常：source 已处理，resume 不必重跑 LLM）。
fn fold_page_write_outcomes(outcomes: &[PageWriteOutcome]) -> (usize, bool) {
    let pages_written = outcomes.iter().filter(|o| **o != PageWriteOutcome::UpsertFailed).count();
    let all_upserted = !outcomes.iter().any(|o| *o == PageWriteOutcome::UpsertFailed);
    (pages_written, all_upserted)
}

/// spec §4：ingest 并发度 clamp——1..=8；0 或异常值 → 1，超上限 → 8。
/// config 侧只存原始值，消费点（run_ingest_job）读取时统一过本函数，
/// 集成测试直接改 state.config.ingest.source_concurrency 后无需自行 clamp。
pub(crate) fn clamp_source_concurrency(n: usize) -> usize {
    n.clamp(1, 8)
}

/// 生成段 → 归并段的通道消息（spec §1）。Done 携带 process_source_path 产出
/// （None = hash 未变跳过）；Failed = 单源生成失败（今日 1300-1305 源级隔离）；
/// Cancelled = ①领任务 peek 命中（归并段负责唯一 mark，B-3 单事件）；
/// JobError = ① peek 的 job 级异常原值透传（保 transient 分类，C-1）。
#[derive(Debug)]
enum Phase1Output {
    Done { sp: String, processed: Option<ProcessedSource> },
    Failed { sp: String, err: String },
    Cancelled,
    JobError(AppError),
}

/// ① 领任务 peek 的三分支判定（纯函数供单测钉死映射语义）。
fn peek_outcome(r: Result<bool, AppError>) -> Option<Phase1Output> {
    match r {
        Ok(false) => None,
        Ok(true) => Some(Phase1Output::Cancelled),
        Err(e) => Some(Phase1Output::JobError(e)),
    }
}

/// dispatch 保序去重（r1 控制器补项）：同 job 重复 source_path 首现保留——
/// 消除"第二出现的生成段跑在第一出现 mark_file_ingested 之前 → hash 未命中
/// 重跑"的角点。
/// 隐含接受面（评审控制器补 2）：含重复 path 的 job 去重后 item 数 <
/// source_paths.len() → processing 阶段的中途 progress 停在 <100（total 取
/// 原始 source 数为分母，去重后 received 封顶不可及）、item_states 条目少于
/// 源数——终态仍是尾段无条件 building_index+100；spec 去重裁定的既定行为，
/// 勿误判为进度 bug。
/// G1 计账：dedup 跳过（ingested_files 同 project+path+content_hash+file_size）
/// 进结构化清单，**不产 warning**——resume 快路径预期行为，G3 汇总是唯一例外。
fn account_dedup_skip(result: &mut IngestJobResult, sp: &str) {
    result.dedup_skipped.push(sp.to_string());
}

/// G2 计账 + 告警：processed 为 Some 但 pages 为空 → zero_page_sources 记一笔 +
/// 单条 actionable warning（bigmodel thinking 静默零页类故障的观测面）。
fn account_zero_page_source(result: &mut IngestJobResult, sp: &str) {
    result.zero_page_sources.push(sp.to_string());
    result
        .warnings
        .push(format!("step2: source {} produced 0 pages (possible truncation/empty output)", sp));
}

/// G3 触发条件（r2 修订，五条件逐条钉死，全 conjunct 不可省）：
/// 等值子条件 `done_this_run == dedup_skipped.len()` ⇔ done 增量全部来自
/// dedup-skip ⇔ 无 prior-done 残留、无正常完成源（防混合 resume 误触发）；
/// `total_sources > 0` 在等值条件下恒冗余，保留为防御守卫（routes/ingest.rs:50
/// 不校验 source_paths 非空）。纯函数，单测/Task 6 集成复用同一条件。
fn g3_all_sources_dedup_skipped(
    total_sources: usize,
    written: usize,
    failed_this_run: usize,
    dedup_skipped_len: usize,
    done_this_run: usize,
) -> bool {
    total_sources > 0
        && written == 0
        && failed_this_run == 0
        && dedup_skipped_len > 0
        && done_this_run == dedup_skipped_len
}

/// G3 汇总告警文案（N = dedup_skipped.len()，等值条件迫使 N = 全部源数）。
fn g3_all_dedup_skipped_warning(dedup_skipped_len: usize) -> String {
    format!("all {} sources dedup-skipped (unchanged content) — if a repair reingest was intended, clear ingested_files rows first (backup!)", dedup_skipped_len)
}

/// reserved 三页（wiki/index.md / wiki/log.md / wiki/overview.md）不进嵌入集（2026-11-30
/// 根因修复）：wiki/index.md 每次 ingest 全量重建（全库页面链接清单，~1.06MB → ~3k chunks），
/// 曾随 collected 每次全嵌——oversized lone group 路由每次白烧本地 bge-m3（实测中位
/// 约 74 s，n=22、最大 244 s；提交说明里的「2-3 分钟」量级偏高约一倍），且把
/// 纯链接行灌进向量库。reserved 由 rebuild_reserved_pages 自行落库、靠 FTS 检索；
/// 存量向量已一次性清库。判定位是 embedding::is_reserved_page_path（唯一事实源，精确
/// 三页——不是 wiki/ 前缀：research/review 的 wiki/ 内容页要嵌）；本函数是 ingest 调用点
/// 的防御层——不变量本体已下沉到 embed_and_store 咽喉点（2026-12-01 I-3），这里过滤
/// 只为让「对账口径 = 嵌入口径」同源。纯函数单测钉不变量。
fn embed_eligible_pages(pages: &[(String, String)]) -> Vec<(String, String)> {
    pages
        .iter()
        .filter(|(p, _)| !crate::services::embedding::is_reserved_page_path(p))
        .cloned()
        .collect()
}

pub(crate) fn dedupe_targets(source_paths: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for sp in source_paths {
        if seen.insert(sp.clone()) {
            out.push(sp.clone());
        }
    }
    out
}

/// 归并段进度（spec §2）：完成 item 数 → 百分比。total=0 恒 0（max(1) 守卫，
/// 与今日 (i+1)*100/total.max(1) 分母口径一致）。
pub(crate) fn item_progress(done: usize, total: usize) -> i32 {
    (done * 100 / total.max(1)) as i32
}

/// spec §6 生成段计数不变量：归并段循环正常结束（channel 关闭）后调用，
/// 已收数 < expected 且未见 Cancelled/JobError（二者在循环内提前 return）
/// = generator panic 等异常终止 → Err 走 mark_job_failed（manual_retry 自愈）。
pub(crate) fn verify_generator_completeness(received: usize, expected: usize) -> Result<(), AppError> {
    if received < expected {
        return Err(AppError::InternalError(format!(
            "generator terminated early: received {} of {} items",
            received, expected
        )));
    }
    Ok(())
}

/// W3：加载 project 行的 ingest 上下文（team_id + ingest_language，单查询）。
/// ingest_language 语义（迁移 017）：NULL → 不注入语言指令（原英文中性行为）；
/// 有值 → prompt 注入 LANGUAGE RULE + reserved 三模板语言分流。
/// pub 供集成测试验证装配链（SQL 设值 → Some；默认 NULL → None）。
pub async fn load_project_ingest_context(
    state: &AppState,
    project_id: i32,
) -> Result<(i32, Option<String>), AppError> {
    sqlx::query_as("SELECT team_id, ingest_language FROM projects WHERE id = $1")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::ResourceNotFound("project not found".into()))
}

/// ingest job 核心入口。A/B 未就绪前处理 .md 文件为纯文本（无 LLM）。
pub async fn run_ingest_job(
    state: &AppState,
    job: &IngestJob,
) -> Result<IngestJobResult, AppError> {
    let (team_id, ingest_language) = load_project_ingest_context(state, job.project_id).await?;
    let language = ingest_language.as_deref();

    let mut result = IngestJobResult {
        new_pages: vec![],
        merged_pages: vec![],
        merge_stats: vec![],
        dedup_skipped: vec![],
        zero_page_sources: vec![],
        updated_reserved: vec![],
        warnings: vec![],
    };
    let mut collected: Vec<(String, String)> = Vec::new();
    // merge provider 懒获取（评审 A-M6）：首次碰撞才取，失败并入整页回退（I1）
    let mut merge_provider: Option<Box<dyn StreamChatProvider>> = None;

    // —— §1 dispatch：prior-done 过滤 + 保序去重 ——
    let is_prior_done = |sp: &str| -> bool {
        job.item_states
            .as_array()
            .map(|arr| {
                arr.iter().any(|v| {
                    v.get("path").and_then(|p| p.as_str()) == Some(sp)
                        && v.get("status").and_then(|s| s.as_str()) == Some("done")
                })
            })
            .unwrap_or(false)
    };
    // prior-done 计入 done_this_run（今日 1116-1121 语义：历史成功不算 all-failed）。
    // 经 is_prior_done 逐 path 判定 = 与 source_paths 天然求交——item_states 理论上
    // 可含非本 job 路径的条目，交集计数防 progress 初值虚高（评审控制器补 1）。
    let prior_done: usize = job
        .source_paths
        .iter()
        .filter(|sp| is_prior_done(sp.as_str()))
        .count();
    let mut done_this_run = prior_done;
    // G3 计数器：本次 run 的失败源数（Phase1 Failed + Phase2 全 upsert 失败两臂都递增，
    // 漏计后者则 [dedup 跳过+写库故障] 混合形态会把 DB 故障误导为「清 ingested_files 重投」）。
    let mut failed_this_run = 0usize;
    let targets: Vec<String> = dedupe_targets(&job.source_paths)
        .into_iter()
        .filter(|sp| !is_prior_done(sp))
        .collect();
    let expected = targets.len();
    let total = job.source_paths.len();

    // §2 清单 + cap 联动（I-5，不变）
    let context_size = crate::services::llm::get_llm_config(&state.db, job.project_id)
        .await
        .map(|c| c.context_size.max(0) as u32)
        .unwrap_or(128_000);
    let paths_cap = existing_paths_cap(context_size) as usize;
    let concept_entity_pairs = fetch_concept_entity_pairs(state, job.project_id).await;

    // stage 单一化（spec §2 唯一表示法变化）：processing + item 计数进度
    let _ = ingest_queue::update_job_stage(state, job.id, "processing", item_progress(prior_done, total)).await;

    // —— §1 生成段（独立 task：buffered(N) 保序 + channel(32) 解耦防饿死）——
    let raw_concurrency = state.config.ingest.source_concurrency;
    let n = clamp_source_concurrency(raw_concurrency);
    // spec §4：超界 clamp 落 warn（观测性——评审 M-1）
    if n != raw_concurrency {
        tracing::warn!(raw = raw_concurrency, clamped = n, "INGEST__SOURCE_CONCURRENCY out of 1..=8, clamped");
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Phase1Output>(32);
    {
        let state = state.clone();
        let job_id = job.id;
        let project_id = job.project_id;
        let language_owned = ingest_language.clone();
        let concept_entity_pairs = concept_entity_pairs.clone();
        let paths_cap_usize = paths_cap as usize;
        let source_paths_owned = job.source_paths.clone();
        tokio::spawn(async move {
            use futures::StreamExt;
            let mut stream = futures::stream::iter(targets)
                .map(|sp| {
                    let state = state.clone();
                    let language = language_owned.clone();
                    let concept_entity_pairs = concept_entity_pairs.clone();
                    let source_paths = source_paths_owned.clone();
                    async move {
                        // ① 领任务检查点（peek 只读——B-3：并发 peek 零副作用，
                        // 唯一 mark 在归并段收变体时执行）
                        if let Some(out) = peek_outcome(ingest_queue::peek_cancel(&state, job_id).await) {
                            return out;
                        }
                        match process_source_path(
                            &state,
                            project_id,
                            team_id,
                            &sp,
                            language.as_deref(),
                            &concept_entity_pairs,
                            paths_cap_usize,
                            &source_paths,
                        )
                        .await
                        {
                            Ok(p) => Phase1Output::Done { sp, processed: p },
                            Err(e) => Phase1Output::Failed { sp, err: e.to_string() },
                        }
                    }
                })
                .buffered(n);
            while let Some(item) = stream.next().await {
                // spec §6：变体（Cancelled/JobError）之后不再 send——后续 poll 只会
                // 再产变体（零工作 peek），break 省一次空转（评审 M-7 对齐字面）
                let terminal = matches!(item, Phase1Output::Cancelled | Phase1Output::JobError(_));
                if tx.send(item).await.is_err() {
                    break; // 归并段提前 return（JobError/§6）→ rx drop；在飞 future abort（B-2，安全）
                }
                if terminal {
                    break;
                }
            }
        });
    }

    // —— §2 归并段（按源序串行：竞争点全部在此消解）——
    let mut received = 0usize;
    while let Some(item) = rx.recv().await {
        received += 1;
        match item {
            Phase1Output::Cancelled => {
                // 唯一的 mark（B-3 单事件保证；spec §5 终止信号）；失败不吞——
                // job 会停留 running，须可见以便 recover_pending 重投。
                if let Err(e) = ingest_queue::mark_job_cancelled(state, job.id).await {
                    tracing::error!("mark_job_cancelled for {}: {}——job 停留 running，待 recover_pending 重投", job.id, e);
                }
                return Err(AppError::Cancelled);
            }
            Phase1Output::JobError(e) => return Err(e),
            Phase1Output::Failed { sp, err } => {
                failed_this_run += 1;
                // 今日 1300-1305 原样：源级隔离
                result.warnings.push(format!("process {}: {}", sp, err));
                let _ = ingest_queue::update_item_state(state, job.id, &sp, "failed", Some(&err)).await;
            }
            Phase1Output::Done { sp, processed: None } => {
                account_dedup_skip(&mut result, &sp);
                let _ = ingest_queue::update_item_state(state, job.id, &sp, "done", None).await;
                done_this_run += 1;
            }
            Phase1Output::Done { sp, processed: Some(mut processed) } => {
                if processed.link_downgrades > 0 {
                    result.warnings.push(format!(
                        "redlink: downgraded {} unresolvable wikilinks to plain text from {}",
                        processed.link_downgrades, sp
                    ));
                }
                if processed.scaffold_strips > 0 {
                    result.warnings.push(format!(
                        "step2: stripped {} pipeline scaffolding artifact(s) from FILE blocks of {}",
                        processed.scaffold_strips, sp
                    ));
                }
                let pages_to_write = processed.pages.len();
                // G2 零页源：processed 为 Some 但 pages 为空 → 计账 + 单条 actionable
                // warning（bigmodel thinking 静默零页类故障的观测面）。
                if pages_to_write == 0 {
                    account_zero_page_source(&mut result, &sp);
                }
                // 红链降级索引的 cohort (path,title) 对：提升到循环前计算（loop 改
                // iter_mut 后循环内不可再不可变借用 processed.pages；本对仅含
                // path/title，循环体只改 sources/frontmatter，提升语义等价）。
                let current_pairs: Vec<(String, String)> = processed
                    .pages
                    .iter()
                    .map(|p| (p.path.clone(), p.title.clone().unwrap_or_default()))
                    .collect();
                let mut outcomes: Vec<PageWriteOutcome> = Vec::with_capacity(pages_to_write);
                for page in processed.pages.iter_mut() {
                    // 护栏 v2（2026-09-12 ECE 批根因收口）：incoming 数组只保路径
                    // 形态，非路径显示名搬 citations 出口——约束①：只滤 incoming、
                    // 必须在 union 之前；下方 merge 口的 sanitize_sources（C1）作用
                    // 于并集后数组（含存量 I9 政策留守引用），严禁改挂全剥语义。
                    // 约束②：内容性引文有出口，与收官留档政策一致。
                    let (mut kept, stripped) = sanitize_incoming_sources(&page.sources);
                    if !kept.iter().any(|o| o == &sp) {
                        kept.push(sp.clone());
                    }
                    page.sources = serde_json::json!(kept);
                    relocate_citations(&mut page.frontmatter, &stripped);
                    if !stripped.is_empty() {
                        result.warnings.push(format!(
                            "guard-v2: relocated {} non-path source entr{} to frontmatter.citations of {}",
                            stripped.len(),
                            if stripped.len() == 1 { "y" } else { "ies" },
                            page.path
                        ));
                    }
                    // frontmatter 同步同一份（列与元数据不劈叉）。
                    if let Some(obj) = page.frontmatter.as_object_mut() {
                        obj.insert("sources".into(), page.sources.clone());
                    }
                    // 【删除今日 1147-1153 的页级 check_cancel 块——drain 裁定：
                    // cancel 后已生成 cohort 完整落库，F1 威胁由 ① 关口 + 有界
                    // cohort 结构性约束（spec §2）】
                    //
                    // —— 以下今日 1155-1250 代码逐字保留、注释精简（transcripts
                    // guard 理由 / 膨胀哨兵 / merge 回退等原注释未随迁，原文可溯
                    // git show c7b93abc:src-server/src/services/ingest_pipeline.rs）——
                    if is_llm_generated_path(&page.path) {
                        tracing::warn!(path = %page.path, source = %sp, "skip LLM page into transcripts/ namespace");
                        outcomes.push(PageWriteOutcome::GuardSkipped);
                        continue;
                    }
                    if !is_llm_writable_namespace(&page.path) {
                        tracing::warn!(path = %page.path, source = %sp, "skip LLM page outside writable namespaces (concepts/ entities/ notes/)");
                        outcomes.push(PageWriteOutcome::GuardSkipped);
                        continue;
                    }
                    let existing = match fetch_existing_page(state, job.project_id, &page.path).await {
                        Ok(e) => e,
                        Err(err) => {
                            result.warnings.push(format!("fetch existing {}: {}", page.path, err));
                            outcomes.push(PageWriteOutcome::UpsertFailed);
                            continue;
                        }
                    };
                    let mode = existing
                        .as_ref()
                        .map_or(CollisionMode::Replace, |e| collision_mode(&e.sources, &page.sources, &sp));
                    let merged_write: Option<Result<(String, serde_json::Value), String>> = match (&mode, existing.as_ref()) {
                        (CollisionMode::Merge, Some(e)) => {
                            if merge_provider.is_none() {
                                match llm_stream::provider_for_project(state, job.project_id).await {
                                    Ok(p) => merge_provider = Some(p),
                                    Err(err) => result.warnings.push(format!("merge provider unavailable: {}", err)),
                                }
                            }
                            match merge_provider.as_ref() {
                                Some(p) => match merge_pages_via(&**p, language, &sp, &e.content, &page.content).await {
                                    Ok(mut merged_content) => {
                                        // 膨胀哨兵（原 80% inflation watch）已移至合并成功
                                        // 记账处（update_merged_page Ok 分支），按 F-A/F-B 新
                                        // 规则结构化分流进 merge_stats，此处不再发 warning。
                                        // 处方 E·merge 口（试点 2026-09-08 补）：merge 输入含旧版
                                        // 正文，存量红链会借合并还魂（our-dreams-lesson ×4 实证）
                                        // ——落库前跑同一降级；现查 DB + 本响应块 pairs 与生成口
                                        // 同语义，查库失败 fail-open（C1 同款，宁漏降不误降）。
                                        if merged_content.contains("[[") {
                                            match sqlx::query_as::<_, (String, String)>(
                                                "SELECT path, COALESCE(title, '') FROM wiki_pages WHERE project_id = $1",
                                            )
                                            .bind(job.project_id)
                                            .fetch_all(&state.db)
                                            .await
                                            {
                                                Ok(db_pairs) => {
                                                    let idx = build_link_index(&db_pairs, &current_pairs);
                                                    let n =
                                                        downgrade_links_in_str(&mut merged_content, &idx);
                                                    if n > 0 {
                                                        tracing::warn!(
                                                            path = %page.path,
                                                            downgraded = n,
                                                            "redlink: merge 输出降级存量红链（处方 E·merge 口）"
                                                        );
                                                        result.warnings.push(format!(
                                                            "redlink: downgraded {} legacy wikilinks in merged {}",
                                                            n, page.path
                                                        ));
                                                    }
                                                }
                                                Err(err) => {
                                                    tracing::warn!(
                                                        path = %page.path,
                                                        error = %err,
                                                        "redlink: merge 口查库失败，跳过降级（fail-open，防批量误降级）"
                                                    );
                                                }
                                            }
                                        }
                                        let mut merged = union_sources(&e.sources, &page.sources, &sp);
                                        sanitize_sources(&mut merged, &sp); // C1（评审）：剥 existing 带入的存量占位符
                                        Some(Ok((merged_content, merged)))
                                    }
                                    Err(err) => Some(Err(format!("merge {}: {} — fallback replace", page.path, err))),
                                }
                                None => Some(Err(format!("merge {}: no provider — fallback replace", page.path))),
                            }
                        }
                        _ => None,
                    };
                    match merged_write {
                        Some(Ok((merged_content, merged_sources))) => match existing.as_ref() {
                            Some(e) => {
                                // 护栏 v2 约束②：incoming 被剥的显示名条目（已在
                                // :1629 搬入 page.frontmatter.citations）须活过 merge——
                                // 并入 existing frontmatter 后再写，防 merge 丢出口。
                                let mut merged_fm = e.frontmatter.clone();
                                relocate_citations(&mut merged_fm, &stripped);
                                match update_merged_page(state, job.project_id, &page.path, &merged_content, &merged_sources, &merged_fm).await {
                                    Ok(()) => {
                                        result.merged_pages.push(page.path.clone());
                                        // F-A 结构化分流 + F-B 阈值收紧：膨胀页级记录进
                                        // merge_stats（仅 path/merged_len/combined_len，勿塞
                                        // 内容片段）；仅 merged > combined（100%）且
                                        // > 20KB 才升 warning，其余 stats-only。
                                        let combined_len = e.content.len() + page.content.len();
                                        let merged_len = merged_content.len();
                                        result.merge_stats.push(serde_json::json!({
                                            "path": page.path,
                                            "merged_len": merged_len,
                                            "combined_len": combined_len,
                                        }));
                                        if merge_inflation_is_warning(merged_len, combined_len) {
                                            result.warnings.push(format!(
                                                "merge {}: output longer than combined inputs ({} > {} bytes, inflation watch)",
                                                page.path, merged_len, combined_len
                                            ));
                                        }
                                        if !merged_content.trim().is_empty() {
                                            collected.push((page.path.clone(), merged_content));
                                        } else {
                                            // 防御分支（复审记档）：当前不可达——merge_pages_via
                                            // 对空内容直接 Err 走 fallback，合并成功永不返回空。
                                            // 留守是防上游语义变化时静默漏删向量。
                                            // 真窄缝=check_cancel（:2016）恰在收尾批嵌入前——
                                            // cancel/中途 Err 会丢 collected 批，合并页向量停在
                                            // 合并前内容（32 页沉淀同类）＝已知重开，QC 战役
                                            // staleness 检查+PUT 重嵌兜底；勿加内联钩子（双重嵌入）。
                                            let _ = crate::services::embedding::delete_embedding(
                                                &*state.vector_store, job.project_id, &page.path,
                                            )
                                            .await;
                                        }
                                        outcomes.push(PageWriteOutcome::Upserted);
                                    }
                                    Err(err) => {
                                        result.warnings.push(format!("update merged {}: {}", page.path, err));
                                        outcomes.push(PageWriteOutcome::UpsertFailed);
                                    }
                                }
                            }
                            None => unreachable!("merge 分支必有 existing"),
                        },
                        Some(Err(warn)) => {
                            result.warnings.push(warn);
                            match upsert_wiki_page(state, job.project_id, page).await {
                                Ok(path) => {
                                    result.new_pages.push(path.clone());
                                    if let Some(text) = page_content_for_embed(page) {
                                        collected.push((path, text));
                                    }
                                    outcomes.push(PageWriteOutcome::Upserted);
                                }
                                Err(err) => {
                                    result.warnings.push(format!("upsert {}: {}", sp, err));
                                    outcomes.push(PageWriteOutcome::UpsertFailed);
                                }
                            }
                        }
                        None => match upsert_wiki_page(state, job.project_id, page).await {
                            Ok(path) => {
                                result.new_pages.push(path.clone());
                                if let Some(text) = page_content_for_embed(page) {
                                    collected.push((path, text));
                                }
                                outcomes.push(PageWriteOutcome::Upserted);
                            }
                            Err(err) => {
                                result.warnings.push(format!("upsert {}: {}", sp, err));
                                outcomes.push(PageWriteOutcome::UpsertFailed);
                            }
                        },
                    }
                }
                // —— 今日 1252-1298 逐字保留（fold 计账 + deferred-write + item_state）——
                let (pages_written, all_upserted) = fold_page_write_outcomes(&outcomes);
                if all_upserted {
                    if let Err(e) = mark_file_ingested(
                        state,
                        job.project_id,
                        &sp,
                        &processed.content_hash,
                        processed.file_size,
                        &processed.file_type,
                    )
                    .await
                    {
                        result.warnings.push(format!("mark ingested {}: {}", sp, e));
                    }
                    if !processed.reviews.is_empty() {
                        if let Err(e) = crate::services::review::insert_review_items(
                            state,
                            job.project_id,
                            &processed.reviews,
                        )
                        .await
                        {
                            result.warnings.push(format!("insert reviews for {}: {}", sp, e));
                        }
                    }
                }
                if pages_written > 0 || pages_to_write == 0 {
                    let _ = ingest_queue::update_item_state(state, job.id, &sp, "done", None).await;
                    done_this_run += 1;
                } else {
                    failed_this_run += 1;
                    let _ = ingest_queue::update_item_state(
                        state,
                        job.id,
                        &sp,
                        "failed",
                        Some("all page upserts failed"),
                    )
                    .await;
                }
            }
        }
        // 每 item 完成推进进度（含 Failed 与 hash 跳过——spec §2）
        let _ = ingest_queue::update_job_stage(state, job.id, "processing", item_progress(prior_done + received, total)).await;
    }

    // §6 计数不变量：循环正常结束但收数短缺 = generator 异常终止（Cancelled/
    // JobError 已在循环内提前 return，不会到达此处）
    verify_generator_completeness(received, expected)?;

    // —— 尾段（今日 1317-1360 逐字保留：check_cancel 兜底 + building_index +
    // reserved 重建 + all-failed 判定 + 批量 embed）——
    if let Err(e) = ingest_queue::check_cancel(state, job.id).await {
        return Err(e);
    }
    let _ = ingest_queue::update_job_stage(state, job.id, "building_index", 100).await;
    match rebuild_reserved_pages(state, job.project_id, language).await {
        Ok(reserved) => {
            // reserved（wiki/ 前缀三页）已由 rebuild_reserved_pages 自行落库，仅记档；
            // 不再并入 collected——它们不进嵌入集（embed_eligible_pages 防御性过滤兜底）。
            result.updated_reserved = reserved.iter().map(|(p, _)| p.clone()).collect();
        }
        Err(e) => result.warnings.push(format!("reserved pages: {}", e)),
    }
    let total_sources = job.source_paths.len();
    if total_sources > 0 && done_this_run == 0 && !result.warnings.is_empty() {
        return Err(AppError::InternalError(format!(
            "all {} source(s) failed: {}",
            total_sources,
            result.warnings.join("; ")
        )));
    }
    // G3 全跳过汇总告警（all-failed 判定的对偶面：零产出但零失败）：
    // 五条件全成立 = 本 run 的 done 增量全部来自 dedup-skip 且零页落库——
    // 等值子条件（done_this_run == dedup_skipped.len()）排除 prior-done 残留
    // 与正常完成源，防混合 resume 误触发。written 收尾现算，勿用 done_this_run。
    let written = result.new_pages.len() + result.merged_pages.len();
    if g3_all_sources_dedup_skipped(
        total_sources,
        written,
        failed_this_run,
        result.dedup_skipped.len(),
        done_this_run,
    ) {
        result.warnings.push(g3_all_dedup_skipped_warning(result.dedup_skipped.len()));
    }
    if let Err(e) = ingest_queue::check_cancel(state, job.id).await {
        return Err(e);
    }
    // reserved 页不进嵌入集：collected 现已不含 reserved，embed_eligible_pages 是钉死
    // 不变量的防御层——将来任何路径重新把 reserved 塞进 collected 也不会复活「index 每次
    // 全嵌」。不变量本体另在 embed_and_store 咽喉点兜底（2026-12-01 I-3）。对账（P1 评审④）
    // 同用过滤后集合，口径一致。
    let embed_pages = embed_eligible_pages(&collected);
    if !embed_pages.is_empty() {
        match crate::services::embedding::embed_and_store(
            &*state.vector_store,
            state.config.embedding.as_ref(),
            &state.http,
            job.project_id,
            &embed_pages,
        )
        .await
        {
            Ok(outcome) => {
                // P1 评审③：逐页回落仍失败的页（毒性页已隔离，不阻断 job）
                for (path, e) in &outcome.failures {
                    result.warnings.push(format!("embed page {} failed (isolated): {}", path, e));
                }
                // P1 评审④收官对账：embed 声称成功也要对库——旧实现单请求失败整 job
                // 静默无向量（全库 3835 页积压教训），失败即沉淀无感知
                let paths: Vec<String> = embed_pages.iter().map(|(p, _)| p.clone()).collect();
                match sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM unnest($1::text[]) AS p(path) \
                     WHERE NOT EXISTS (SELECT 1 FROM embeddings e \
                       WHERE e.project_id = $2 AND e.wiki_page_id = p.path)",
                )
                .bind(&paths)
                .bind(job.project_id)
                .fetch_one(&state.db)
                .await
                {
                    Ok(missing) if missing > 0 => result.warnings.push(format!(
                        "embed 对账：{}/{} 待嵌页缺向量（沉淀检测，须补嵌）",
                        missing,
                        paths.len()
                    )),
                    Ok(_) => {}
                    Err(e) => result.warnings.push(format!("embed 对账查询失败: {}", e)),
                }
            }
            Err(e) => result.warnings.push(format!("embed batch: {}", e)),
        }
    }

    Ok(result)
}

/// 单 source_path 处理：A（llm-wiki-parser 全格式解析）+ B（两步 LLM 生成 wiki pages）。
/// 返回 Some(ProcessedSource) 表示需落库；返回 None 表示内容未变已跳过（不再重复 mark）。
/// W3：`language` 来自 projects.ingest_language，穿透到 step1/step2/dedicated review 三处 prompt。
/// §2：`existing_paths` 为既有 concepts/entities 页清单（run_ingest_job 每 job 查一次），
/// 注入 step2 prompt 促成跨源 slug 收敛。`existing_paths_cap` 为清单截断 cap（与查询
/// LIMIT 同源，run_ingest_job 传入），控制截断注明阈值（终审 F5）。
async fn process_source_path(
    state: &AppState,
    project_id: i32,
    team_id: i32,
    source_path: &str,
    language: Option<&str>,
    concept_entity_pairs: &[(String, String)],
    existing_paths_cap: usize,
    source_paths: &[String],
) -> Result<Option<ProcessedSource>, AppError> {
    // 经 StorageBackend trait 读字节（Phase 1 抽象收敛：与 files.rs docx/xlsx 分支一致，S3 就绪）
    let bytes = state.storage.read_bytes(team_id, project_id, source_path).await?;

    // —— A: 用 llm-wiki-parser 解析文档（按扩展名 dispatch pdf/docx/xlsx/pptx/.md）——
    let parsed = llm_wiki_parser::parse_bytes(source_path, &bytes)
        .map_err(|e| AppError::InternalError(format!("parse {}: {}", source_path, e)))?;
    let file_type = parsed.meta.file_type.clone();
    let text = parsed.text;
    // parsed.images 暂不处理（保留后续扩展）

    // 内容 hash 去重
    use sha2::{Digest, Sha256};
    let content_hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    let file_size = text.len() as i64;
    if let Some(existing) =
        check_ingested_file(state, project_id, source_path, &content_hash, file_size).await
    {
        if existing.content_hash == content_hash && existing.file_size == file_size {
            return Ok(None); // 已摄入且内容未变，跳过（不再重复 mark）
        }
    }

    // —— B: 两步 LLM 流程 ——
    // 查 step1 缓存（content-hash，跨 project 复用）
    let step1_result: serde_json::Value = if let Some(cached) =
        check_step1_cache(state, &content_hash).await
    {
        cached
    } else {
        // context_budget 从 team provider 的 context_size 推导，适配不同模型
        // (如 Qwen3.6-35B-A3B 可能非 128k)；无 provider 配置时回退 128k（与原
        // 硬编码一致，不引入回归）；.max(8000) 保留下限防止 context_size<8000 下溢。
        let context_size = crate::services::llm::get_llm_config(&state.db, project_id)
            .await
            .map(|c| c.context_size)
            .unwrap_or(128_000);
        let context_budget = ((context_size - 8000).max(8000)) as usize;
        let chunks = chunk_document(&text, context_budget);
        let analyses: Vec<serde_json::Value> = if chunks.len() == 1 {
            vec![step1_analyze(state, project_id, &chunks[0], language).await?]
        } else {
            let mut v = vec![];
            for chunk in &chunks {
                v.push(step1_analyze(state, project_id, chunk, language).await?);
            }
            v
        };
        let merged = merge_analyses(&analyses);
        // 形状守卫（评审 R10）：非对象 merged → 直接报错走解析失败路径（本次 source
        // failed，resume 可重试），不再「仅跳过缓存仍流向 step2」。is_object 才入
        // 缓存（Task 6 r3 belt-and-braces）——守卫通过后此处 merged 必为对象。
        let merged = merged_step1_result(project_id, merged)?;
        cache_step1_result(state, &content_hash, &merged).await?;
        merged
    };

    // r2 处方 A（零 API 相关性选摘）：step1 概念/实体名 → 白名单精确/子串匹配选摘，
    // neighbors 优先与基础表合并去重（相关概念不再被 a-e 字母序截断挤掉）。
    let merged_paths = {
        let base = base_paths_from_pairs(concept_entity_pairs, existing_paths_cap);
        let neighbors = related_existing_paths(&step1_result, concept_entity_pairs, existing_paths_cap);
        merge_paths(&base, &neighbors, existing_paths_cap)
    };
    let llm_output = step2_generate(
        state,
        project_id,
        &text,
        &step1_result,
        language,
        &merged_paths,
        existing_paths_cap,
        source_paths,
        source_path,
    )
    .await?;
    let (blocks, scaffold_strips) = parse_file_blocks(&llm_output);
    if scaffold_strips > 0 {
        tracing::warn!(source = %source_path, stripped = scaffold_strips,
            "step2 FILE blocks contained pipeline scaffolding (malformed END / REVIEW segment)——stripped");
    }
    // 静默零页观测防线（2026-09-02 直播回放批 4aadfd65 教训）：LLM 输出非空但解析
    // 零块 = 结构性异常（如 thinking 烧爆预算后正文残缺），比"零块零页"的既定
    // done 语义更危险——留 warn 痕（不 fail，保持零门槛 done 兼容），复盘可查。
    if blocks.is_empty() && !llm_output.trim().is_empty() {
        let head: String = llm_output.chars().take(120).collect();
        tracing::warn!(
            len = llm_output.len(),
            head = %head,
            "step2 output non-empty but zero FILE blocks parsed——suspicious (thinking bleed / format drift?)"
        );
    }
    let mut pages: Vec<WikiPageInsert> = blocks
        .into_iter()
        .map(|b| WikiPageInsert {
            path: b.path,
            title: b.title,
            content: b.content,
            frontmatter: b.frontmatter,
            page_type: b.page_type,
            sources: b.sources,
            images: b.images,
        })
        .collect();

    // r2 处方 E：链接校验兜底——现查 DB 双索引（path+title 全 project），加上本响应
    // 自身块路径（按定义必然落库），不可解析链接降级纯文本。落块口位置天然在 embed
    // 批（:1447）之前；≤7 在途并发兄弟盲区按计划记 warning 承认（不在此查在途源）。
    let link_downgrades = {
        // C1（实现评审）：查询失败必须跳过整个降级块——空索引会把该响应指向全部
        // 既有页的链接批量降级并烧进 DB（不可逆）。fail-open 只漏降级几条、可经
        // re-ingest 自愈；此处宁可不降。
        match sqlx::query_as::<_, (String, String)>(
            "SELECT path, COALESCE(title, '') FROM wiki_pages WHERE project_id = $1",
        )
        .bind(project_id)
        .fetch_all(&state.db)
        .await
        {
            Ok(db_pairs) => {
                // I3：本响应块以真实 (path, title) 入索引——空 title 会让
                // [[新页标题]] 假阳性降级（落库后 graph.rs title 表本可解析）。
                let current_pairs: Vec<(String, String)> = pages
                    .iter()
                    .map(|p| (p.path.clone(), p.title.clone().unwrap_or_default()))
                    .collect();
                let idx = build_link_index(&db_pairs, &current_pairs);
                let n = downgrade_unresolvable_links(&mut pages, &idx);
                if n > 0 {
                    tracing::warn!(
                        source = %source_path,
                        downgraded = n,
                        "redlink: unresolvable [[wikilinks]] downgraded to plain text (处方 E)"
                    );
                }
                n
            }
            Err(err) => {
                tracing::warn!(
                    source = %source_path,
                    error = %err,
                    "redlink: 链接校验查库失败，跳过降级块（fail-open，防批量误降级）"
                );
                0
            }
        }
    };

    // Phase B: 计算 review（compute-only，无 DB 写）= step2 解析 + 3rd-call dedicated stage。
    let mut reviews = crate::services::review::parse_review_blocks(&llm_output, source_path);
    match crate::services::llm_stream::provider_for_project(state, project_id).await {
        Ok(provider) => {
            match crate::services::review::run_dedicated_review_stage(
                state,
                project_id,
                source_path,
                &text,
                &step1_result,
                &llm_output,
                &*provider,
                language,
            )
            .await
            {
                Ok(ded) => reviews.extend(ded),
                Err(e) => tracing::warn!("dedicated review stage failed for {}: {}", source_path, e),
            }
        }
        Err(e) => tracing::warn!("provider for dedicated review stage ({}): {}", source_path, e),
    }
    // 批内按 (review_type, title) 去重，避免 step2 与 dedicated 重复
    let mut seen = std::collections::HashSet::new();
    reviews.retain(|r| seen.insert((r.review_type.clone(), r.title.clone())));

    // 不在此 mark_file_ingested / insert reviews：元数据 + reviews 上浮给 run_ingest_job，
    // 待 wiki_pages 成功落库后再 mark + insert（守 deferred-write 不变量：upsert 失败 →
    // 不 mark → 下次重处理；不插 review → 无孤儿/重复）。
    Ok(Some(ProcessedSource { pages, reviews, content_hash, file_size, file_type, link_downgrades, scaffold_strips }))
}

/// 取页面用于嵌入的文本（content 非空时）；None 表示不适合嵌入。
fn page_content_for_embed(page: &WikiPageInsert) -> Option<String> {
    let t = page.content.trim();
    if t.is_empty() { None } else { Some(t.to_string()) }
}

/// upsert wiki_pages 记录（UNIQUE(project_id, path)）。
pub(crate) async fn upsert_wiki_page(
    state: &AppState,
    project_id: i32,
    page: &WikiPageInsert,
) -> Result<String, AppError> {
    sqlx::query(
        "INSERT INTO wiki_pages (project_id, path, title, content, frontmatter, page_type, sources, images) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (project_id, path) DO UPDATE SET \
           title = EXCLUDED.title, content = EXCLUDED.content, \
           frontmatter = EXCLUDED.frontmatter, page_type = EXCLUDED.page_type, \
           sources = EXCLUDED.sources, images = EXCLUDED.images, updated_at = NOW()",
    )
    .bind(project_id)
    .bind(&page.path)
    .bind(&page.title)
    .bind(&page.content)
    .bind(&page.frontmatter)
    .bind(&page.page_type)
    .bind(&page.sources)
    .bind(&page.images)
    .execute(&state.db)
    .await?;
    Ok(page.path.clone())
}

/// 同路径既有页（合并所需列子集；NULL 列容错为空值——老行可能未写）。
struct ExistingPage {
    content: String,
    sources: serde_json::Value,
    frontmatter: serde_json::Value,
}

async fn fetch_existing_page(
    state: &AppState,
    project_id: i32,
    path: &str,
) -> Result<Option<ExistingPage>, AppError> {
    let row = sqlx::query_as::<_, (String, Option<serde_json::Value>, Option<serde_json::Value>)>(
        "SELECT content, sources, frontmatter FROM wiki_pages WHERE project_id = $1 AND path = $2",
    )
    .bind(project_id)
    .bind(path)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|(content, sources, frontmatter)| ExistingPage {
        content,
        sources: sources.unwrap_or(serde_json::json!([])),
        frontmatter: frontmatter.unwrap_or(serde_json::json!({})),
    }))
}

/// 合并页落库：content/sources 用合并结果；frontmatter 保留 existing 仅同步 sources 键；
/// title/page_type/images 不动（保留 existing，wikilink/图谱锚稳定，spec §1）。
async fn update_merged_page(
    state: &AppState,
    project_id: i32,
    path: &str,
    merged_content: &str,
    merged_sources: &serde_json::Value,
    existing_frontmatter: &serde_json::Value,
) -> Result<(), AppError> {
    let mut fm = existing_frontmatter.clone();
    if let Some(obj) = fm.as_object_mut() {
        obj.insert("sources".into(), merged_sources.clone());
    }
    sqlx::query(
        "UPDATE wiki_pages SET content = $3, sources = $4, frontmatter = $5, updated_at = NOW() \
         WHERE project_id = $1 AND path = $2",
    )
    .bind(project_id)
    .bind(path)
    .bind(merged_content)
    .bind(merged_sources)
    .bind(&fm)
    .execute(&state.db)
    .await?;
    Ok(())
}

/// reserved 三模板的纯渲染（W3：按 language 分流中英文案）。
/// zh 文案 = zh-batch（32b7395a）现行中文；en 文案 = zh-batch 前英文原文恢复为代码内
/// 常量（`# Project Index` / `# Ingestion Log` / `# Overview / **Total pages:**`）。
/// 抽为纯函数供语言分流单测（无 DB 依赖）。
fn render_reserved_pages(
    language: Option<&str>,
    pages: &[(String, Option<String>)],
    log_rows: &[(String, chrono::DateTime<chrono::Utc>)],
    page_count: i64,
    type_counts: &[(String, i64)],
) -> Vec<(String, String)> {
    let mut index = format!("# {}\n\n", localized(language, "页面索引", "Project Index"));
    for (path, title) in pages {
        let name = title.as_deref().unwrap_or(path);
        index.push_str(&format!("- [{}]({})\n", name, path));
    }

    let mut log = format!("# {}\n\n", localized(language, "摄入日志", "Ingestion Log"));
    for (path, ts) in log_rows {
        log.push_str(&format!("- {}: {}\n", ts.format("%Y-%m-%d %H:%M"), path));
    }

    let overview_header = localized(language, "总览", "Overview");
    let pages_label = localized(language, "**页面总数：**", "**Total pages:**");
    let mut overview = format!("# {}\n\n{} {}\n\n", overview_header, pages_label, page_count);
    for (t, c) in type_counts {
        overview.push_str(&format!("- {}: {}\n", t, c));
    }

    vec![
        ("wiki/index.md".to_string(), index),
        ("wiki/log.md".to_string(), log),
        ("wiki/overview.md".to_string(), overview),
    ]
}

/// 事务内全量重建 wiki/index.md / wiki/log.md / wiki/overview.md（路径必须带 wiki/ 前缀）。
/// MVP: log.md 取最近 100 条。
/// 返回 (path, content) 元组，供调用方批量嵌入（内容本就在函数体内构造，零额外查询）。
/// W3：`language` 驱动三模板中英文案分流（NULL/非中文 → 英文）。
async fn rebuild_reserved_pages(
    state: &AppState,
    project_id: i32,
    language: Option<&str>,
) -> Result<Vec<(String, String)>, AppError> {
    let mut tx = state.db.begin().await?;

    // index.md——列出所有非 reserved 页面
    let pages: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT path, title FROM wiki_pages WHERE project_id = $1 \
         AND path NOT IN ('wiki/index.md','wiki/log.md','wiki/overview.md') ORDER BY path",
    )
    .bind(project_id)
    .fetch_all(&mut *tx)
    .await?;

    // log.md——最近 100 条摄入记录
    let log_rows: Vec<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT original_path, ingested_at FROM ingested_files WHERE project_id = $1 \
         ORDER BY ingested_at DESC LIMIT 100",
    )
    .bind(project_id)
    .fetch_all(&mut *tx)
    .await?;

    // overview.md——统计页数与类型分布
    let page_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wiki_pages WHERE project_id = $1 \
         AND path NOT IN ('wiki/index.md','wiki/log.md','wiki/overview.md')",
    )
    .bind(project_id)
    .fetch_one(&mut *tx)
    .await?;
    let type_counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT page_type, count(*) AS cnt FROM wiki_pages WHERE project_id = $1 \
         AND path NOT IN ('wiki/index.md','wiki/log.md','wiki/overview.md') GROUP BY page_type",
    )
    .bind(project_id)
    .fetch_all(&mut *tx)
    .await?;

    // 组装 reserved（path, content）——纯渲染（语言分流）+ 零额外查询
    let reserved = render_reserved_pages(language, &pages, &log_rows, page_count, &type_counts);
    // Upsert 三条 reserved（按引用，保留 reserved 供返回）
    for (path, content) in &reserved {
        sqlx::query(
            "INSERT INTO wiki_pages (project_id, path, title, content, page_type) \
             VALUES ($1, $2, $3, $4, 'system') \
             ON CONFLICT (project_id, path) DO UPDATE SET title=$3, content=$4, updated_at=NOW()",
        )
        .bind(project_id)
        .bind(path)
        .bind(path)
        .bind(content)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(reserved)
}

// ── 测试 ──

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_document_short_no_split() {
        let text = "Hello world.\n\nShort doc.";
        let chunks = chunk_document(text, 1000);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], text);
    }

    #[test]
    fn chunk_document_splits_by_paragraph_boundary() {
        let para = "A".repeat(200);
        let text = format!("{}\n\n{}", para, para);
        let budget = estimate_tokens(&para) + 10;
        let chunks = chunk_document(&text, budget);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn chunk_document_hard_split_long_paragraph() {
        let sentences: Vec<String> = (0..50).map(|i| format!("Sentence {}. ", i)).collect();
        let text = sentences.join("");
        let budget = estimate_tokens(&sentences[..10].join(""));
        let chunks = chunk_document(&text, budget);
        assert!(chunks.len() > 1, "long paragraph should be split");
    }

    // —— 多源累积合并 §1：碰撞判定（评审 I2 收紧 + A-M3 set 语义）——

    // —— F-A/F-B：merge 膨胀阈值收紧（2026-09-14）——
    #[test]
    fn inflation_over_100pct_and_over_20kb_still_warns() {
        // >100% 且 >20KB → 真膨胀，仍在 warnings
        assert!(merge_inflation_is_warning(30_000, 25_000));
        assert!(merge_inflation_is_warning(20_001, 20_000));
    }

    #[test]
    fn inflation_80_to_100pct_stats_only() {
        // 80-100% 区间：不再报 warning（旧 80% 阈值的噪音源）
        assert!(!merge_inflation_is_warning(9_500, 10_000));
        assert!(!merge_inflation_is_warning(10_000, 10_000)); // 恰好 100%，未超过
        assert!(!merge_inflation_is_warning(30_000, 30_000));
    }

    #[test]
    fn inflation_over_100pct_but_under_20kb_stats_only() {
        // 超过 100% 但绝对量 ≤20KB → stats-only
        assert!(!merge_inflation_is_warning(15_000, 10_000));
        assert!(!merge_inflation_is_warning(20_000, 19_999));
    }

    #[test]
    fn merge_stats_item_carries_only_three_keys() {
        // F-A：merge_stats 每项仅 path/merged_len/combined_len 三键，无内容片段
        let item = serde_json::json!({
            "path": "notes/a.md",
            "merged_len": 123,
            "combined_len": 100,
        });
        let keys: Vec<&str> = item.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        assert_eq!(keys.len(), 3);
        assert!(keys.contains(&"path") && keys.contains(&"merged_len") && keys.contains(&"combined_len"));
    }

    #[test]
    fn collision_mode_single_current_source_equal_replaces() {
        assert_eq!(
            collision_mode(&serde_json::json!(["raw/a.md"]), &serde_json::json!(["raw/a.md"]), "raw/a.md"),
            CollisionMode::Replace
        );
    }

    #[test]
    fn collision_mode_duplicate_elements_set_semantics() {
        // 畸变重复元素：set 语义判 Replace
        assert_eq!(
            collision_mode(&serde_json::json!(["raw/a.md"]), &serde_json::json!(["raw/a.md", "raw/a.md"]), "raw/a.md"),
            CollisionMode::Replace
        );
    }

    #[test]
    fn collision_mode_multi_element_equal_set_merges() {
        // 多元素巧合相等不得静默覆盖多源累积页（评审 I2）
        assert_eq!(
            collision_mode(&serde_json::json!(["raw/a.md", "raw/b.md"]), &serde_json::json!(["raw/b.md", "raw/a.md"]), "raw/a.md"),
            CollisionMode::Merge
        );
    }

    #[test]
    fn collision_mode_disjoint_or_null_merges() {
        assert_eq!(
            collision_mode(&serde_json::json!(["raw/a.md"]), &serde_json::json!(["raw/b.md"]), "raw/b.md"),
            CollisionMode::Merge
        );
        assert_eq!(
            collision_mode(&serde_json::Value::Null, &serde_json::json!(["raw/b.md"]), "raw/b.md"),
            CollisionMode::Merge
        );
    }

    // —— union_sources：去重保序 + 当前 sp 尾插（评审 A-M4）——
    #[test]
    fn union_sources_dedup_order_tail_append_current() {
        let u = union_sources(&serde_json::json!(["a.md"]), &serde_json::json!(["b.md", "a.md"]), "c.md");
        assert_eq!(u, serde_json::json!(["a.md", "b.md", "c.md"]));
    }

    #[test]
    fn sanitize_sources_placeholder_replaced_by_sp() {
        let mut s = serde_json::json!(["source.md"]);
        sanitize_sources(&mut s, "sources/transcripts/a-12345678.md");
        assert_eq!(s, serde_json::json!(["sources/transcripts/a-12345678.md"]));
    }

    #[test]
    fn sanitize_sources_empty_array_becomes_sp() {
        let mut s = serde_json::json!([]);
        sanitize_sources(&mut s, "raw/sources/Book/Ch01.md");
        assert_eq!(s, serde_json::json!(["raw/sources/Book/Ch01.md"]));
    }

    #[test]
    fn sanitize_sources_keeps_real_entries_drops_placeholder_unions_sp() {
        let mut s = serde_json::json!(["a.md", "source.md"]);
        sanitize_sources(&mut s, "b.md");
        assert_eq!(s, serde_json::json!(["a.md", "b.md"]));
    }

    #[test]
    fn sanitize_sources_no_double_append_when_sp_present() {
        let mut s = serde_json::json!(["b.md"]);
        sanitize_sources(&mut s, "b.md");
        assert_eq!(s, serde_json::json!(["b.md"]));
    }

    #[test]
    fn sanitize_sources_non_array_value_rebuilt_from_sp() {
        let mut s = serde_json::json!("source.md"); // LLM 偶发非数组形态
        sanitize_sources(&mut s, "sp.md");
        assert_eq!(s, serde_json::json!(["sp.md"]));
    }

    #[test]
    fn sanitize_after_union_strips_existing_placeholder() {
        // C1（评审）：merge 分支 union 的 existing 取 DB 现值，可能带存量占位符——
        // union 后 sanitize 必须剥净，否则存量坏值借合并还魂。
        let mut s = union_sources(
            &serde_json::json!(["source.md"]),
            &serde_json::json!(["x.md"]),
            "sp.md",
        );
        sanitize_sources(&mut s, "sp.md");
        assert_eq!(s, serde_json::json!(["x.md", "sp.md"]));
    }

    // —— 护栏 v2：incoming 只保路径形态 + citations 出口（ECE 批根因收口）——
    #[test]
    fn sanitize_incoming_strips_display_entries_keeps_paths() {
        let (kept, stripped) = sanitize_incoming_sources(&serde_json::json!(
            ["Everyone-Can-Use-English Ch03", "raw/sources/B/C.md", "sources/transcripts/t-1.md"]
        ));
        assert_eq!(
            kept,
            vec!["raw/sources/B/C.md".to_string(), "sources/transcripts/t-1.md".to_string()]
        );
        assert_eq!(stripped, vec!["Everyone-Can-Use-English Ch03".to_string()]);
    }

    #[test]
    fn sanitize_incoming_drops_placeholder_and_empty_without_citation_exit() {
        // 空串/占位符沿 v1 丢弃语义，不进 citations 出口（无引文价值）
        let (kept, stripped) = sanitize_incoming_sources(&serde_json::json!(["source.md", "", "raw/sources/B/C.md"]));
        assert_eq!(kept, vec!["raw/sources/B/C.md".to_string()]);
        assert!(stripped.is_empty());
    }

    #[test]
    fn sanitize_incoming_non_array_yields_empty_kept_and_no_stripped() {
        let (kept, stripped) = sanitize_incoming_sources(&serde_json::json!("source.md"));
        assert!(kept.is_empty());
        assert!(stripped.is_empty());
    }

    #[test]
    fn sanitize_incoming_out_of_scope_prefix_stripped() {
        // 错命名空间形态（I9 残渣族 transcripts/X）无 sources//raw/ 前缀 → 搬出口
        let (kept, stripped) = sanitize_incoming_sources(&serde_json::json!(["transcripts/x-1.md"]));
        assert!(kept.is_empty());
        assert_eq!(stripped, vec!["transcripts/x-1.md".to_string()]);
    }

    #[test]
    fn relocate_citations_merges_dedups_and_creates_key() {
        let mut fm = serde_json::json!({"title": "T", "citations": ["A"]});
        relocate_citations(&mut fm, &["A".to_string(), "B".to_string()]);
        assert_eq!(fm, serde_json::json!({"title": "T", "citations": ["A", "B"]}));
        let mut fm2 = serde_json::json!({}); // 缺 citations 键则建
        relocate_citations(&mut fm2, &["C".to_string()]);
        assert_eq!(fm2, serde_json::json!({"citations": ["C"]}));
    }

    #[test]
    fn relocate_citations_rebuilds_non_object_frontmatter_and_noop_on_empty() {
        let mut fm = serde_json::json!("oops"); // LLM 偶发非对象形态 → 重建为对象
        relocate_citations(&mut fm, &["D".to_string()]);
        assert_eq!(fm, serde_json::json!({"citations": ["D"]}));
        let mut untouched = serde_json::json!({"k": 1});
        relocate_citations(&mut untouched, &[]); // stripped 空 no-op，frontmatter 不动
        assert_eq!(untouched, serde_json::json!({"k": 1}));
    }

    #[test]
    fn relocate_citations_coerces_non_array_scalar() {
        // 签收条件①：非数组标量 coerce 进数组保原值，不得静默覆盖
        let mut fm = serde_json::json!({"citations": "legacy-note"});
        relocate_citations(&mut fm, &["S".to_string()]);
        assert_eq!(fm, serde_json::json!({"citations": ["legacy-note", "S"]}));
        let mut num = serde_json::json!({"citations": 42});
        relocate_citations(&mut num, &["S".to_string()]);
        assert_eq!(num, serde_json::json!({"citations": ["42", "S"]}));
        let mut nul = serde_json::json!({"citations": null});
        relocate_citations(&mut nul, &["S".to_string()]);
        assert_eq!(nul, serde_json::json!({"citations": ["S"]}));
    }

    #[test]
    fn union_sources_malformed_tolerated() {
        let u = union_sources(&serde_json::Value::Null, &serde_json::json!(["b.md", 42]), "c.md");
        assert_eq!(u, serde_json::json!(["b.md", "c.md"]));
    }

    #[test]
    fn parse_file_blocks_single_block() {
        let text = "---FILE: concepts/test.md ---\n---\ntitle: Test\ntype: concept\n---\n# Test\nBody text.\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].path, "concepts/test.md");
        assert_eq!(blocks[0].title.as_deref(), Some("Test"));
        assert_eq!(blocks[0].frontmatter["type"], "concept");
        assert!(blocks[0].content.contains("Body text."));
    }

    #[test]
    fn parse_file_blocks_multiple_blocks() {
        let text = "---FILE: a.md ---\n---\ntitle: A\n---\nBody A\n---END FILE---\n\n---FILE: b.md ---\n---\ntitle: B\n---\nBody B\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].path, "a.md");
        assert_eq!(blocks[1].path, "b.md");
    }

    #[test]
    fn parse_file_blocks_no_blocks() {
        assert!(parse_file_blocks("Just some text.").0.is_empty());
    }

    #[test]
    fn parse_file_blocks_code_fence_aware() {
        let text = "---FILE: code.md ---\n---\ntitle: Code\n---\n```\n---END FILE---\n```\nReal end here.\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].content.contains("---END FILE---"), "fence content preserved");
        assert!(blocks[0].content.contains("Real end here."));
    }

    #[test]
    fn parse_file_blocks_lenient_end_delimiter() {
        // FILE 块加固（2026-09-08 试点发现）：畸形 END（多余空格）必须照样闭块，
        // 否则其后的 ---REVIEW: 脚手架整段吸进正文（实证 table-retelling-strategy 事故）。
        // 复验 #2 观察项随批：无尾连字符 `---END FILE` 形态同样闭块（b.md 的 END）。
        let text = "---FILE: concepts/a.md ---\n# A\n正文。\n---END FILE ---\n\n---REVIEW: missing-page | 校核\nOPTIONS: Skip\n---END REVIEW---\n---FILE: concepts/b.md ---\n# B\nBody B\n---END FILE";
        let (blocks, strips) = parse_file_blocks(text);
        assert_eq!(blocks.len(), 2, "malformed END must close the block");
        assert!(blocks[0].content.contains("正文。"));
        assert!(!blocks[0].content.contains("END FILE"), "{}", blocks[0].content);
        assert!(!blocks[0].content.contains("REVIEW"), "{}", blocks[0].content);
        assert!(blocks[1].content.contains("Body B"));
        assert_eq!(strips, 0, "END 由解析器闭块处理；块外 REVIEW 自然丢弃");
    }

    #[test]
    fn parse_file_blocks_strips_review_segment_inside_block() {
        // REVIEW 段写在块内（规范 END 之前）→ 落块前剥离并计数
        let text = "---FILE: concepts/a.md ---\n# A\n正文第一段。\n---REVIEW: missing-page | 校核\nOPTIONS: Skip\n---END REVIEW---\n---END FILE---";
        let (blocks, strips) = parse_file_blocks(text);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].content.contains("正文第一段。"));
        assert!(!blocks[0].content.contains("REVIEW"), "{}", blocks[0].content);
        assert_eq!(strips, 1);
    }

    // ── W2：step2 FILE block path 确定性校验（m3-impl-review 次级收编）──

    #[test]
    fn parse_file_blocks_drops_non_slug_paths() {
        // 中文 / 空格 / 大写 → 该页按解析失败处理（不入 blocks）
        let text = "---FILE: 概念/机器学习.md ---\n# A\nBody\n---END FILE---\n\
                    ---FILE: concepts/My Page.md ---\n# B\nBody\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        assert!(
            blocks.is_empty(),
            "non-slug paths must be dropped, got {:?}",
            blocks.iter().map(|b| b.path.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn parse_file_blocks_keeps_slug_paths_incl_transcripts() {
        // 合法 ASCII slug 形态照常解析；transcripts/ 前缀路径本就是 slug 形态，
        // 照常通过——run_ingest_job 的 transcripts/ 对账守卫（is_llm_generated_path）不受影响
        let text = "---FILE: concepts/my-page_v2.0.md ---\n# A\nBody\n---END FILE---\n\
                    ---FILE: transcripts/t9-sess-1.md ---\n# T\nBody\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        let paths: Vec<&str> = blocks.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(paths, vec!["concepts/my-page_v2.0.md", "transcripts/t9-sess-1.md"]);
    }

    #[test]
    fn namespace_typo_normalizer_boundaries() {
        // 2026-10-15 entity/ 残根战役：三单数形归一，前缀边界（复数形/形似词/裸 slug）不得误伤
        assert_eq!(normalize_namespace_typo("entity/think-textbook.md").as_deref(), Some("entities/think-textbook.md"));
        assert_eq!(normalize_namespace_typo("concept/a.md").as_deref(), Some("concepts/a.md"));
        assert_eq!(normalize_namespace_typo("note/a.md").as_deref(), Some("notes/a.md"));
        assert_eq!(normalize_namespace_typo("entities/a.md"), None, "复数形不得再命中");
        assert_eq!(normalize_namespace_typo("concepts/a.md"), None);
        assert_eq!(normalize_namespace_typo("notes/a.md"), None, "note/ 与 notes/ 前缀边界");
        assert_eq!(normalize_namespace_typo("entityy/a.md"), None, "形似前缀不命中");
        assert_eq!(normalize_namespace_typo("transcripts/a.md"), None, "transcripts/ 无单复数语义，不归一（写层守卫拦截）");
        assert_eq!(normalize_namespace_typo("a.md"), None);
    }

    #[test]
    fn parse_file_blocks_normalizes_singular_namespace() {
        // 单数前缀 FILE block 归一回复数形后正常落块，内容不丢
        let text = "---FILE: entity/the-box-of-children.md ---\n# T\n正文。\n---END FILE---\n\
                    ---FILE: concept/reading.md ---\n# C\nBody\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        let paths: Vec<&str> = blocks.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(paths, vec!["entities/the-box-of-children.md", "concepts/reading.md"]);
        assert!(blocks[0].content.contains("正文"), "归一化只改路径，内容必须原样保留");
    }

    #[test]
    fn parse_file_blocks_invalid_path_between_valid_blocks() {
        // 中间页 path 违规被丢弃，不吞前后合法页
        let text = "---FILE: a.md ---\n# A\nBody\n---END FILE---\n\
                    ---FILE: 概念/B页.md ---\n# B\nBody\n---END FILE---\n\
                    ---FILE: c.md ---\n# C\nBody\n---END FILE---";
        let (blocks, _) = parse_file_blocks(text);
        let paths: Vec<&str> = blocks.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(paths, vec!["a.md", "c.md"]);
    }

    #[test]
    fn merged_step1_result_nonobject_fails_not_flows_to_step2() {
        // R10：非对象 merged → Err（解析失败路径，process_source_path 即失败，不再流入
        // step2）。Task 6 r3 时仅跳过缓存写但仍放行——非对象分析进 step2 会产出无效
        // wiki 页，宁可本次失败由队列重试。
        for bad in [
            serde_json::json!([]),
            serde_json::json!(null),
            serde_json::json!("not-an-object"),
            serde_json::json!(42),
            serde_json::Value::Bool(true),
        ] {
            let err = merged_step1_result(614, bad).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("not a JSON object"), "err must name shape: {msg}");
        }
        // 对象照常放行（缓存写 + step2 均不受影响）
        let ok = merged_step1_result(614, serde_json::json!({"entities": []})).unwrap();
        assert!(ok.is_object());
    }

    #[test]
    fn merge_analyses_single_no_change() {
        let a = serde_json::json!({"entities":[{"name":"E1"}],"connections":[],"contradictions":[]});
        let merged = merge_analyses(&[a.clone()]);
        assert_eq!(merged, a);
    }

    #[test]
    fn merge_analyses_dedup_entities() {
        let a = serde_json::json!({"entities":[{"name":"E1"},{"name":"E2"}],"connections":[],"contradictions":[]});
        let b = serde_json::json!({"entities":[{"name":"E2"},{"name":"E3"}],"connections":[],"contradictions":[]});
        let merged = merge_analyses(&[a, b]);
        let names: Vec<String> = merged["entities"].as_array().unwrap()
            .iter().map(|e| e["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["E1","E2","E3"]);
    }

    #[test]
    fn replace_image_paths_basic() {
        let text = "See ![alt](page3_image1.png) and ![alt2](image2.jpg)";
        let images = vec![("page3_image1.png".into(), vec![]), ("image2.jpg".into(), vec![])];
        let result = replace_image_paths(text, 42, &images);
        assert!(result.contains("media/42/page3_image1.png"));
        assert!(result.contains("media/42/image2.jpg"));
        // 原始 (name) 形式应被替换；name 作为新前缀子串存在属正常。
        assert!(!result.contains("(page3_image1.png)"));
        assert!(!result.contains("(image2.jpg)"));
    }

    // ── step1_chat（ChatOpts 构造 / 上下文降档重试）──

    use crate::services::llm_stream::{ChatOpts, LlmError, TokenDelta};
    use async_trait::async_trait;
    use futures::stream::{BoxStream, StreamExt};

    /// 脚本化 mock provider：按 script 依次返回（Err = stream_chat 立即失败；
    /// Ok = 按序 yield TokenDelta 流），并记录每次收到的 ChatOpts **与 messages**
    /// （W3/W2 测试捕获实际发给 LLM 的 prompt 文本）供断言。
    /// script 耗尽后再被调用会 panic（用于断言"无多余重试"）。
    struct ScriptedProvider {
        calls: std::sync::Mutex<Vec<ChatOpts>>,
        messages: std::sync::Mutex<Vec<Vec<crate::services::llm_stream::ChatMessage>>>,
        script: std::sync::Mutex<
            std::collections::VecDeque<Result<Vec<TokenDelta>, LlmError>>,
        >,
    }

    impl ScriptedProvider {
        fn new(script: Vec<Result<Vec<TokenDelta>, LlmError>>) -> Self {
            Self {
                calls: std::sync::Mutex::new(vec![]),
                messages: std::sync::Mutex::new(vec![]),
                script: std::sync::Mutex::new(script.into()),
            }
        }

        /// 第 `call` 次 LLM 调用的 user message 全文（prompt 注入断言入口）。
        fn user_message_content(&self, call: usize) -> String {
            self.messages.lock().unwrap()[call]
                .iter()
                .find(|m| m.role == "user")
                .map(|m| m.content.clone())
                .expect("scripted call must have a user message")
        }
    }

    #[async_trait]
    impl crate::services::llm_stream::StreamChatProvider for ScriptedProvider {
        async fn stream_chat(
            &self,
            messages: Vec<crate::services::llm_stream::ChatMessage>,
            opts: ChatOpts,
        ) -> Result<BoxStream<'static, Result<TokenDelta, LlmError>>, LlmError> {
            self.calls.lock().unwrap().push(opts);
            self.messages.lock().unwrap().push(messages);
            let next = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted provider got more stream_chat calls than scripted");
            match next {
                Err(e) => Err(e),
                Ok(deltas) => Ok(futures::stream::iter(deltas.into_iter().map(Ok::<_, LlmError>)).boxed()),
            }
        }
        fn provider_type(&self) -> &'static str { "openai" }
        fn model_name(&self) -> &str { "test-model" }
    }

    #[tokio::test]
    async fn step1_chat_uses_max_tokens_32000() {
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("{\"entities\":[]}".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 5 },
            TokenDelta::Done,
        ])]);
        let (text, usage, effective_max) =
            step1_chat(&provider, 614, "sys", "prompt", "doc text").await.unwrap();
        assert_eq!(text, "{\"entities\":[]}");
        assert_eq!(usage, Some((10, 5)));
        assert_eq!(effective_max, 32000);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].max_tokens, 32000, "step1 ChatOpts.max_tokens must be 32000");
        assert_eq!(calls[0].temperature, 0.3);
        assert_eq!(calls[0].model, "test-model");
        assert_eq!(calls[0].system_prompt.as_deref(), Some("sys"));
        assert_eq!(calls[0].timeout_secs, None);
    }

    #[tokio::test]
    async fn step1_chat_no_retry_on_other_errors() {
        // 非上下文类错误（限流）必须直接失败，不触发降档重试。
        let provider = ScriptedProvider::new(vec![Err(LlmError::RateLimited { reset_at: None })]);
        let err = step1_chat(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        assert!(matches!(err, AppError::LlmApiError(_)));
        assert_eq!(provider.calls.lock().unwrap().len(), 1, "non-context error must not retry");
    }

    #[tokio::test]
    async fn step1_chat_retries_once_at_16000_on_context_limit() {
        // OpenAI/vLLM 风格的 context 超限错误体 → 恰好一次降档重试。
        let provider = ScriptedProvider::new(vec![
            Err(LlmError::ApiError {
                status: 400,
                body: "{\"error\":{\"message\":\"This model's maximum context length is 32768 tokens. However, you requested 34124 tokens\",\"type\":\"invalid_request_error\"}}".into(),
            }),
            Ok(vec![
                TokenDelta::Text("{\"entities\":[]}".into()),
                TokenDelta::Usage { prompt_tokens: 9000, completion_tokens: 800 },
                TokenDelta::Done,
            ]),
        ]);
        let (_text, usage, effective_max) =
            step1_chat(&provider, 614, "sys", "prompt", "doc").await.unwrap();
        assert_eq!(usage, Some((9000, 800)));
        assert_eq!(effective_max, 16000);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "context limit should trigger exactly one retry");
        assert_eq!(calls[0].max_tokens, 32000);
        assert_eq!(calls[1].max_tokens, 16000);
        // 重试复用原请求（同 system_prompt / temperature）
        assert_eq!(calls[1].system_prompt.as_deref(), Some("sys"));
        assert_eq!(calls[1].temperature, 0.3);
    }

    #[tokio::test]
    async fn step1_chat_no_unbounded_retry() {
        // 降档重试仍失败（context 超限在 16000 下依旧不可满足）→ 直接失败，不再重试。
        // script 只给 2 项：若实现错误地发起第 3 次调用，ScriptedProvider 会 panic 使测试失败。
        let provider = ScriptedProvider::new(vec![
            Err(LlmError::ApiError {
                status: 400,
                body: "prompt is too long: 156213 tokens > 200000 maximum".into(),
            }),
            Err(LlmError::ApiError {
                status: 400,
                body: "prompt is too long: 156213 tokens > 200000 maximum".into(),
            }),
        ]);
        let err = step1_chat(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        assert!(matches!(err, AppError::LlmApiError(_)));
        assert_eq!(provider.calls.lock().unwrap().len(), 2, "exactly one retry, no more");
    }

    // ── step1 解析失败自动重试一次（瞬态模型输出兜底）──

    /// 提前 EOS 的半截 JSON：合法前缀、在字符串值内部截断（无闭合 `}`）。
    /// 直接 from_str 与 extract_json_object fuzzy 均无法恢复——复现 2026-08-18
    /// 夜间 5/48 失败样本的形态（本地 omlx 内存压力 → finish_reason=stop 但内容不全）。
    const PARTIAL_JSON: &str =
        "{\"entities\":[{\"name\":\"Karpathy\",\"summary\":\"partial summary cut mid-stri";

    #[tokio::test]
    async fn step1_analyze_parse_retry_recovers_transient_partial_json() {
        // 第一次：半截 JSON（解析失败）；第二次：完整合法 JSON → 成功。
        // script 恰好 2 项：若实现不重试（1 次调用后直接报错）或重试超过一次（第 3 次调用 panic），测试都会失败。
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(
                    "{\"entities\":[{\"name\":\"E1\"}],\"connections\":[],\"contradictions\":[]}".into(),
                ),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 50 },
                TokenDelta::Done,
            ]),
        ]);
        let v = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap();
        assert_eq!(v["entities"][0]["name"], "E1", "retry 响应必须是最终解析结果");
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            2,
            "解析失败必须恰好重试一次 LLM 调用"
        );
        // 重试是全新的 step1_chat（同入参）：system_prompt / temperature / max_tokens 保持一致
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls[0].system_prompt, calls[1].system_prompt);
        assert_eq!(calls[0].temperature, calls[1].temperature);
        assert_eq!(calls[0].max_tokens, calls[1].max_tokens);
    }

    #[tokio::test]
    async fn step1_analyze_parse_retry_gives_up_after_one_retry() {
        // 两次都是半截 JSON → 失败；错误信息须提及 retried once；恰好 2 次调用（无第三次）。
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
        ]);
        let err = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        match err {
            AppError::LlmApiError(msg) => assert!(
                msg.contains("retried once"),
                "错误信息必须注明已重试一次，实际: {msg}"
            ),
            other => panic!("expected LlmApiError, got {:?}", other),
        }
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            2,
            "重试失败后不得有第三次调用"
        );
    }

    // ── 控制字符修复层（2026-08-23：夜批 2 失败件根因——字符串内裸控制字符）──

    #[test]
    fn repair_escapes_raw_control_chars_inside_strings() {
        // 字符串值内嵌裸 \n 与 \t（源文本真实换行/制表，非转义序列）→ 修复后合法
        let raw = "{\"a\":\"第一行\n第二行\t结尾\",\"b\":1}";
        let repaired = repair_json_control_chars(raw).expect("须检出并修复");
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("修复后必须可解析");
        assert_eq!(v["a"], "第一行\n第二行\t结尾", "转义须保留原字符语义");
    }

    #[test]
    fn repair_ignores_clean_json_and_legal_whitespace() {
        // 干净 JSON + 字符串外裸换行（合法空白）+ 已转义 \n（两字符）→ 均无需修复
        assert_eq!(repair_json_control_chars("{\"a\":\"x\\ny\"}"), None);
        assert_eq!(repair_json_control_chars("{\n  \"a\": 1\n}"), None);
    }

    #[test]
    fn repair_parity_of_escapes_across_string_boundary() {
        // 字符串内非控制 Unicode（中文/emoji）原样穿透；转义引号 \" 不误判字符串边界
        let raw = "{\"a\":\"说\\\"引号\\\"内\n换行\",\"b\":\"中文😀\"}";
        let repaired = repair_json_control_chars(raw).expect("须修复裸换行");
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("修复后必须可解析");
        assert_eq!(v["a"], "说\"引号\"内\n换行");
        assert_eq!(v["b"], "中文😀");
    }

    #[test]
    fn repair_missing_value_quote_observed_pattern() {
        // 2026-08-23 实锤形态：冒号后直接中文文本、闭合引号健在（line 104 col 21）
        let raw = "{\"description\":主要受外部奖励（如成绩）驱动的学生。\",\"n\":1}";
        let repaired = repair_json_text(raw).expect("须检出缺开引号");
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("修复后必须可解析");
        assert_eq!(v["description"], "主要受外部奖励（如成绩）驱动的学生。");
    }

    #[test]
    fn repair_combined_missing_quote_and_control_char() {
        // 两类畸形叠加（夜批失败件实测：缺开引号【闭合健在】+ 值区间内裸换行）
        let raw = "{\"a\":第一行\n第二行\",\"b\":2}";
        let repaired = repair_json_text(raw).expect("须链式修复两类畸形");
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("修复后必须可解析");
        assert_eq!(v["a"], "第一行\n第二行");
    }

    #[test]
    fn repair_no_false_positive_on_legal_json() {
        // 合法 JSON（含数字/布尔/null/嵌套/负数/空数组）任何修复层都不得改动
        let legal = "{\"a\":\"x\",\"n\":-1,\"t\":true,\"f\":false,\"z\":null,\"arr\":[1,\"s\",{\"k\":\"v\"}],\"obj\":{}}";
        assert_eq!(repair_json_missing_value_quotes(legal), None);
        assert_eq!(repair_json_control_chars(legal), None);
        assert_eq!(repair_json_text(legal), None);
    }

    #[tokio::test]
    async fn step1_analyze_repair_layer_rescues_without_llm_retry() {
        // 单次响应即含裸控制字符但结构完整：修复层应救回且**不触发** LLM 重试
        let raw = concat!(
            "{\"entities\":[{\"name\":\"Mary\",\"notes\":\"第一行\n第二行\t第三阶\"}],",
            "\"connections\":[],\"contradictions\":[]}"
        );
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text(raw.into()),
            TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 30 },
            TokenDelta::Done,
        ])]);
        let v = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap();
        assert_eq!(v["entities"][0]["name"], "Mary");
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            1,
            "修复层救回后不得发起 LLM 重试"
        );
    }

    #[tokio::test]
    async fn step1_analyze_error_carries_tail_and_serde_diag() {
        // 两次均败：错误信息须含 serde 行列定位与 tail（head-only 曾致截断误诊）
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
        ]);
        let err = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        match err {
            AppError::LlmApiError(msg) => {
                assert!(msg.contains("at line"), "须含 serde 行列定位，实际: {msg}");
                assert!(msg.contains("tail:"), "须含 tail 上下文，实际: {msg}");
                assert!(msg.contains("line_text:"), "须含出错行原文，实际: {msg}");
                assert!(msg.contains("retried once"), "须保留重试语义标注，实际: {msg}");
            }
            other => panic!("expected LlmApiError, got {:?}", other),
        }
    }

    // ── 评审 Minor-6 转正（对抗评审的 E1/E2/A2 临时用例）+ Minor-1/2/5 行为断言 ──

    #[tokio::test]
    async fn step1_repair_fails_then_llm_retry_recovers() {
        // E1：首答畸形（修复介入但产物仍非法）→ 次答干净 → 重试救回，恰 2 次调用
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text("{\"a\":1,,\"b\":2}".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 10 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(
                    "{\"entities\":[{\"name\":\"E1\"}],\"connections\":[],\"contradictions\":[]}".into(),
                ),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 50 },
                TokenDelta::Done,
            ]),
        ]);
        let v = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap();
        assert_eq!(v["entities"][0]["name"], "E1");
        assert_eq!(provider.calls.lock().unwrap().len(), 2, "修复失败须走恰好一次 LLM 重试");
    }

    #[tokio::test]
    async fn step1_repaired_valid_array_still_rejected() {
        // E2：修复后合法但为数组（非对象）→ r3 守卫不放行，重试后终错，恰 2 次调用
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text("[{\"a\":\"x\ty\"}]".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 10 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text("[{\"a\":\"x\ty\"}]".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 10 },
                TokenDelta::Done,
            ]),
        ]);
        let err = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        match err {
            AppError::LlmApiError(msg) => assert!(
                msg.contains("not an object"),
                "末次失败为非对象时错误上下文须记 shape 而非陈旧 serde 定位，实际: {msg}"
            ),
            other => panic!("expected LlmApiError, got {:?}", other),
        }
        assert_eq!(provider.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn repair_misrepair_forms_stay_invalid() {
        // A2（节选）：吞边界误修形态的产物必须仍非法——serde 安全拒绝，不会以
        // 错误语义进入缓存
        for raw in [
            "{\"a\":1,,\"b\":2}",
            "[aaa, \"\"]",
            "{\"a\":xxx, \"b\":1}",
            "[xx,\"y\",1]",
        ] {
            let repaired = repair_json_text(raw);
            if let Some(r) = repaired {
                assert!(
                    serde_json::from_str::<serde_json::Value>(&r).is_err(),
                    "误修产物必须仍非法（输入 {raw:?}）"
                );
            }
            // 产物为 None（无需修复）也合法——原文本就非法不会被返回 None 以外路径放行
        }
    }

    #[test]
    fn repair_trailing_comma_and_structural_nbsp() {
        // Minor-5 覆盖扩展：尾逗号剥除（含收尾前空白）+ 结构位 NBSP 归一化
        let r1 = repair_json_text("[\"a\",]").expect("尾逗号须剥除");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&r1).unwrap()[0], "a");
        let r2 = repair_json_text("{\"a\":1, }").expect("带空白的尾逗号须剥除");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&r2).unwrap()["a"], 1);
        let r3 = repair_json_text("{\u{00A0}\"a\": 1}").expect("结构位 NBSP 须归一化");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&r3).unwrap()["a"], 1);
        // 值前导 NBSP + 缺开引号（评审边界场景，现在可救）
        let r4 = repair_json_text("{\u{00A0}\"a\":\u{00A0}中文\", \"b\": 2}").expect("前导 NBSP 归一后补引号");
        let v4: serde_json::Value = serde_json::from_str(&r4).unwrap();
        assert_eq!(v4["a"], "中文");
        // 串内 NBSP 合法且不受影响
        assert_eq!(repair_json_control_chars("{\"a\":\"x\u{00A0}y\"}"), None);
    }

    #[tokio::test]
    async fn step1_fired_resets_per_attempt_and_shape_context_current() {
        // Minor-1/2：首轮修复介入失败 + 次轮纯解析失败 → 终错 fired=false（不复位
        // 会误报 true）；首轮解析失败 + 次轮合法非对象 → 上下文记 shape 非陈旧定位
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text("{\"a\":1,,\"b\":2}".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 10 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
        ]);
        let err = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap_err();
        match err {
            AppError::LlmApiError(msg) => assert!(
                msg.contains("fired=false"),
                "次轮未触发修复层时 fired 须复位，实际: {msg}"
            ),
            other => panic!("expected LlmApiError, got {:?}", other),
        }

        let provider2 = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text(PARTIAL_JSON.into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 40 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text("[]".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 5 },
                TokenDelta::Done,
            ]),
        ]);
        let err2 = step1_analyze_via(&provider2, 614, "sys", "prompt", "doc").await.unwrap_err();
        match err2 {
            AppError::LlmApiError(msg) => {
                assert!(msg.contains("not an object"), "末轮非对象须为终错原因，实际: {msg}");
                assert!(!msg.contains("at line"), "不得携带次轮已失效的 serde 定位，实际: {msg}");
            }
            other => panic!("expected LlmApiError, got {:?}", other),
        }
    }

    // ── step1 非对象 JSON（"[]"/"null"/标量）不缓存、不返回（Task 6 r3 收编）──
    // serde_json 能解析非对象合法 JSON（数组/null/数字）：一旦放行会被写入 step1
    // 缓存并永久污染同 content-hash 的后续 run（step2 拿到畸形 analysis）。要求：
    // 非对象与解析失败同路径——重试一次真实 LLM 调用，恢复对象则用重试结果；
    // 两次均非对象 → 报错；任何情况下不返回、不缓存非对象。

    #[tokio::test]
    async fn step1_analyze_nonobject_json_retries_and_recovers() {
        // 第一次 "[]"（合法 JSON 数组但非对象）→ 按解析失败重试；第二次合法对象 → 成功。
        let provider = ScriptedProvider::new(vec![
            Ok(vec![
                TokenDelta::Text("[]".into()),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 5 },
                TokenDelta::Done,
            ]),
            Ok(vec![
                TokenDelta::Text(
                    "{\"entities\":[{\"name\":\"E1\"}],\"connections\":[],\"contradictions\":[]}".into(),
                ),
                TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 50 },
                TokenDelta::Done,
            ]),
        ]);
        let v = step1_analyze_via(&provider, 614, "sys", "prompt", "doc").await.unwrap();
        assert!(v.is_object(), "must never return a non-object step1 result");
        assert_eq!(v["entities"][0]["name"], "E1", "retry 响应必须是最终结果");
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            2,
            "非对象必须触发恰好一次真实重试（不得静默放行）"
        );
    }

    #[tokio::test]
    async fn step1_analyze_nonobject_json_all_variants_rejected() {
        // "[]" / "null" / "42" / "\"text\""：两轮全非对象 → 报错（与解析失败同路径，
        // 错误含 retried once）；恰好 2 次调用；绝不返回非对象。
        for bad in ["[]", "null", "42", "\"text\""] {
            let provider = ScriptedProvider::new(vec![
                Ok(vec![
                    TokenDelta::Text(bad.into()),
                    TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 5 },
                    TokenDelta::Done,
                ]),
                Ok(vec![
                    TokenDelta::Text(bad.into()),
                    TokenDelta::Usage { prompt_tokens: 100, completion_tokens: 5 },
                    TokenDelta::Done,
                ]),
            ]);
            let err = step1_analyze_via(&provider, 614, "sys", "prompt", "doc")
                .await
                .unwrap_err();
            match err {
                AppError::LlmApiError(msg) => assert!(
                    msg.contains("retried once"),
                    "非对象两轮失败须与解析失败同路径报错（{bad}）: {msg}"
                ),
                other => panic!("expected LlmApiError for {bad}, got {:?}", other),
            }
            assert_eq!(
                provider.calls.lock().unwrap().len(),
                2,
                "非对象 {bad} 恰好一次重试，无第三次"
            );
        }
    }

    #[test]
    fn is_context_limit_error_matches_provider_bodies() {
        // OpenAI / vLLM 文案（含 JSON 转义后的 error body）
        assert!(is_context_limit_error(&LlmError::ApiError {
            status: 400,
            body: "{\"error\":{\"message\":\"This model's maximum context length is 32768 tokens. However, you requested 34124 tokens\",\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\"}}".into(),
        }));
        // Anthropic 文案
        assert!(is_context_limit_error(&LlmError::ApiError {
            status: 400,
            body: "{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 156213 tokens > 200000 maximum\"}}".into(),
        }));
        // 大小写不敏感
        assert!(is_context_limit_error(&LlmError::ApiError {
            status: 400,
            body: "Maximum Context Length exceeded".into(),
        }));
        // 下划线变体（评审 #2）：OpenAI 兼容网关报 "max_tokens is too large for
        // this model"——不含空格版 "max tokens" 也不含 "context"，必须单独命中
        assert!(is_context_limit_error(&LlmError::ApiError {
            status: 400,
            body: "{\"error\":{\"message\":\"max_tokens is too large for this model\",\"type\":\"invalid_request_error\"}}".into(),
        }));
    }

    #[test]
    fn is_context_limit_error_rejects_others() {
        // 与 context 无关的 API 错误体
        assert!(!is_context_limit_error(&LlmError::ApiError {
            status: 400,
            body: "{\"error\":{\"message\":\"Invalid value for 'temperature'\"}}".into(),
        }));
        // 非 ApiError 变体（限流 / 超时 / 连接失败等）
        assert!(!is_context_limit_error(&LlmError::RateLimited { reset_at: None }));
        assert!(!is_context_limit_error(&LlmError::Timeout(120)));
        assert!(!is_context_limit_error(&LlmError::ConnectionFailed("reset by peer".into())));
    }

    // ── transcripts/ 命名空间守卫（Task 2 / spec §3.2-⑤ 防御）──

    #[test]
    fn llm_generated_page_path() {
        assert!(is_llm_generated_path("transcripts/xx.md"), "transcripts/ 前缀页必须命中守卫");
        assert!(!is_llm_generated_path("transcript-note.md"), "形似前缀但不带 transcripts/ 路径前缀，不命中");
        assert!(!is_llm_generated_path("pages/xx.md"), "普通 LLM 生成页路径不命中");
    }

    #[test]
    fn llm_writable_namespace_whitelist() {
        // 2026-10-15 entity/ 残根战役：写层白名单 = prompt 三前缀，其余 GuardSkipped
        assert!(is_llm_writable_namespace("concepts/a.md"));
        assert!(is_llm_writable_namespace("entities/e1.md"));
        assert!(is_llm_writable_namespace("notes/n.md"));
        assert!(!is_llm_writable_namespace("a.md"), "裸 slug 不在白名单");
        assert!(!is_llm_writable_namespace("entity/a.md"), "单数残根形态兜底拦截（常态被解析层归一化）");
        assert!(!is_llm_writable_namespace("transcripts/t.md"), "transcripts/ 由先行的专属守卫拦截");
        assert!(!is_llm_writable_namespace("examples/e.md"));
        assert!(!is_llm_writable_namespace("wiki/index.md"), "reserved 页不走 step2 通道");
    }

    #[test]
    fn transcripts_guard_only_page_item_done_not_failed() {
        // 边界（计账联动）：唯一生成页撞 transcripts/ 前缀 → 守卫跳过计入 pages_written
        // → item 判 done 非 failed（item 失败条件 pages_written==0 && pages_to_write>0）。
        let pages_to_write = 1usize;
        let (pages_written, all_upserted) =
            fold_page_write_outcomes(&[PageWriteOutcome::GuardSkipped]);
        assert_eq!(pages_written, 1, "guard skip must count toward pages_written");
        assert!(all_upserted, "guard skip is not an upsert failure (mark_file_ingested 仍执行)");
        assert!(
            pages_written > 0 || pages_to_write == 0,
            "唯一页撞前缀必须 done 非 failed"
        );
        // 对照锚（既有语义回归）：唯一页真实 upsert 失败 → 计 0 → failed
        let (w0, up0) = fold_page_write_outcomes(&[PageWriteOutcome::UpsertFailed]);
        assert_eq!(w0, 0);
        assert!(!up0);
        assert!(!(w0 > 0 || pages_to_write == 0), "upsert 全失败仍须 failed");
        // 混合：守卫跳过 + upsert 失败 → 计账上视为部分成功（与既有部分成功语义一致）
        let (wm, upm) =
            fold_page_write_outcomes(&[PageWriteOutcome::GuardSkipped, PageWriteOutcome::UpsertFailed]);
        assert_eq!(wm, 1);
        assert!(!upm);
    }

    // ── G1/G2/G3 dedup 计账与零页/全跳过告警（Task 3+4）──

    fn empty_result() -> IngestJobResult {
        IngestJobResult {
            new_pages: vec![],
            merged_pages: vec![],
            merge_stats: vec![],
            dedup_skipped: vec![],
            zero_page_sources: vec![],
            updated_reserved: vec![],
            warnings: vec![],
        }
    }

    #[test]
    fn dedup_skip_accounts_without_warning() {
        // G1：dedup 跳过只进 dedup_skipped 计账，不产任何 warning
        //（resume 快路径预期行为，G3 汇总是唯一例外）。
        let mut result = empty_result();
        let mut done_this_run = 0usize;
        let mut failed_this_run = 0usize;
        // 模拟 Done { processed: None } 分支的计账动作
        for sp in ["raw/a.md", "raw/b.md"] {
            account_dedup_skip(&mut result, sp);
            done_this_run += 1;
        }
        assert_eq!(result.dedup_skipped, vec!["raw/a.md", "raw/b.md"]);
        assert!(result.warnings.is_empty(), "dedup skip must not push warnings");
        assert_eq!(result.zero_page_sources.len(), 0);
        // 全跳过形态下 G3 才触发（此处只验证条件，warning 注入见 g3 测试）
        assert!(g3_all_sources_dedup_skipped(2, 0, failed_this_run, result.dedup_skipped.len(), done_this_run));
    }

    #[test]
    fn zero_page_source_accounts_one_warning() {
        // G2：processed 为 Some 但 pages 为空 → 1 条 warning + zero_page_sources 计账。
        let mut result = empty_result();
        let pages_to_write = 0usize;
        if pages_to_write == 0 {
            account_zero_page_source(&mut result, "raw/empty.md");
        }
        assert_eq!(result.zero_page_sources, vec!["raw/empty.md"]);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(
            result.warnings[0],
            "step2: source raw/empty.md produced 0 pages (possible truncation/empty output)"
        );
        // 对照：pages 非空不触发
        let mut result2 = empty_result();
        if 2usize == 0 {
            account_zero_page_source(&mut result2, "raw/full.md");
        }
        assert!(result2.warnings.is_empty());
        assert!(result2.zero_page_sources.is_empty());
    }

    #[test]
    fn g3_condition_all_conjuncts() {
        // 全跳过：触发，N = dedup_skipped.len() = 全部源数
        assert!(g3_all_sources_dedup_skipped(2, 0, 0, 2, 2));
        // 五条件逐一证伪（漏任一即不触发）
        assert!(!g3_all_sources_dedup_skipped(0, 0, 0, 2, 2), "total_sources == 0 防御守卫");
        assert!(!g3_all_sources_dedup_skipped(2, 1, 0, 2, 2), "written > 0（正常产出）");
        assert!(!g3_all_sources_dedup_skipped(2, 0, 1, 2, 2), "failed > 0（Phase1/Phase2 失败臂）");
        assert!(!g3_all_sources_dedup_skipped(2, 0, 0, 0, 0), "dedup_skipped 空（纯零产出）");
        assert!(!g3_all_sources_dedup_skipped(2, 0, 0, 1, 2), "done > dedup（prior-done 残留）");
        assert!(!g3_all_sources_dedup_skipped(3, 0, 0, 1, 2), "部分跳过 + 零产出源混合（done > dedup）");
        // 注：total > dedup 时条件仍可成立——dedupe_targets 折叠重复路径后
        //（如 [a,a,b] → targets [a,b] 全跳过），done 增量仍全部来自 dedup-skip，触发正确。
        // 文案：N = dedup_skipped.len()
        assert_eq!(
            g3_all_dedup_skipped_warning(3),
            "all 3 sources dedup-skipped (unchanged content) — if a repair reingest was intended, clear ingested_files rows first (backup!)"
        );
    }

    // ── W3（批 C）：语言规则提为 project 级配置——prompt 注入 + reserved 模板分流 ──

    /// W2 跟进（批 C）：step2 prompt 的 path slug 约束锚文本。
    const SLUG_CONSTRAINT_ANCHOR: &str = "lowercase ASCII slugs";

    #[test]
    fn language_rule_text_none_empty_some_injects() {
        // None → 空串（不注入任何语言指令）
        assert_eq!(language_rule_text(None), "");
        // Some → 指令段：语言值原样内插 + 路径/frontmatter 键/type 枚举保持英文
        let rule = language_rule_text(Some("简体中文"));
        assert!(rule.contains("LANGUAGE RULE"), "有值必须携带标记: {rule}");
        assert!(rule.contains("MUST be in 简体中文"), "语言值原样内插: {rule}");
        assert!(
            rule.contains("Keep paths/frontmatter keys/type enums in English"),
            "{rule}"
        );
    }

    #[test]
    fn render_prompt_replaces_placeholder() {
        // None → 占位符抹除（不残留 {{）；Some → 指令注入
        let none = render_prompt("head\n{{LANGUAGE_RULE}}\ntail", None);
        assert_eq!(none, "head\n\ntail");
        let some = render_prompt("head\n{{LANGUAGE_RULE}}\ntail", Some("简体中文"));
        assert!(some.contains("MUST be in 简体中文"));
        assert!(!some.contains("{{"));
    }

    #[tokio::test]
    async fn step1_prompt_without_language_omits_language_rule() {
        // project 无 language（ingest_language=NULL）→ LLM 实际收到的 prompt 不含
        // 语言指令（原英文中性行为），模板主体完好、占位符无残留。
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("{\"entities\":[]}".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 5 },
            TokenDelta::Done,
        ])]);
        step1_analyze_via(&provider, 614, "sys", &step1_prompt(None), "doc")
            .await
            .unwrap();
        let content = provider.user_message_content(0);
        assert!(
            !content.contains("LANGUAGE RULE"),
            "无 language 不得注入语言指令: {content}"
        );
        assert!(!content.contains("简体中文"), "{content}");
        assert!(!content.contains("{{"), "占位符必须被替换: {content}");
        assert!(content.contains("entities"), "模板主体必须在: {content}");
        assert!(content.contains("<document>"), "{content}");
    }

    #[tokio::test]
    async fn step1_prompt_with_language_injects_rule() {
        // language='简体中文' → prompt 含指令（语言值原样内插）
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("{\"entities\":[]}".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 5 },
            TokenDelta::Done,
        ])]);
        step1_analyze_via(&provider, 614, "sys", &step1_prompt(Some("简体中文")), "doc")
            .await
            .unwrap();
        let content = provider.user_message_content(0);
        assert!(content.contains("LANGUAGE RULE"), "{content}");
        assert!(content.contains("MUST be in 简体中文"), "{content}");
        assert!(!content.contains("{{"), "{content}");
    }

    #[tokio::test]
    async fn step2_prompt_with_language_injects_rule_and_slug_constraint() {
        // Some → 语言指令 + W2 path slug 约束段都在（slug 约束普适始终注入）
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("---FILE: concepts/a.md ---\nx\n---END FILE---".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 5 },
            TokenDelta::Done,
        ])]);
        step2_generate_via(
            &provider,
            "sys",
            &step2_prompt(Some("简体中文")),
            "src text",
            &serde_json::json!({"entities":[]}),
            &[],
            2000,
            &[],
            "src",
        )
        .await
        .unwrap();
        let content = provider.user_message_content(0);
        assert!(content.contains("MUST be in 简体中文"), "{content}");
        assert!(content.contains(SLUG_CONSTRAINT_ANCHOR), "W2 slug 约束必须在: {content}");
        assert!(
            content.contains("Never use spaces, uppercase, parentheses"),
            "{content}"
        );
        // step2 组装结构回归：analysis + source 段照常拼入
        assert!(content.contains("<analysis>"), "{content}");
        assert!(content.contains("<source>"), "{content}");
    }

    #[tokio::test]
    async fn step2_prompt_without_language_keeps_slug_constraint() {
        // None → 无语言指令；W2 slug 约束仍在（确定性约束与语言无关）
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("---FILE: concepts/a.md ---\nx\n---END FILE---".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 5 },
            TokenDelta::Done,
        ])]);
        step2_generate_via(
            &provider,
            "sys",
            &step2_prompt(None),
            "src text",
            &serde_json::json!({"entities":[]}),
            &[],
            2000,
            &[],
            "src",
        )
        .await
        .unwrap();
        let content = provider.user_message_content(0);
        assert!(!content.contains("LANGUAGE RULE"), "{content}");
        assert!(content.contains(SLUG_CONSTRAINT_ANCHOR), "{content}");
        assert!(!content.contains("{{"), "{content}");
    }

    // ── Task 4：§2 slug 对齐清单注入 ──

    #[test]
    fn existing_paths_section_groups_by_namespace_and_notes_truncation() {
        // r2 处方 A：命名空间分组逗号拼接（155 共享 stem 必须带归属）+ 截断注明
        let one = existing_paths_section(
            &["concepts/a.md".into(), "entities/e1.md".into(), "entities/e2.md".into()],
            2000,
        );
        assert!(one.contains("## Existing concept/entity pages"), "{one}");
        assert!(one.contains("concepts: a"), "{one}");
        assert!(one.contains("entities: e1, e2"), "{one}");
        assert!(!one.contains("truncated"), "{one}");

        let many: Vec<String> = (0..2000).map(|i| format!("concepts/p{}.md", i)).collect();
        let sec = existing_paths_section(&many, 2000);
        assert!(sec.contains("list truncated"), "{sec}");

        // 小 cap 语义回归：cap=500、清单恰 500 条（SQL LIMIT 截断的必然形态）→ 注明。
        let capped: Vec<String> = (0..500).map(|i| format!("concepts/c{}.md", i)).collect();
        assert!(
            existing_paths_section(&capped, 500).contains("list truncated"),
            "cap=500 且清单满 500 条时必须注明截断（硬编码漏注明的场景）"
        );

        assert_eq!(existing_paths_section(&[], 2000), "");
    }

    #[test]
    fn existing_paths_cap_links_budget() {
        // r2 处方 A：压缩格式 7 token/条、无 2000 硬上限（clamp 上限改绑页面总数，
        // 由 fetch 内部 count-clamp 承担）；8000 → saturating 0 → max(1)
        assert_eq!(existing_paths_cap(128_000), (120_000 / 4 / 7));
        assert_eq!(existing_paths_cap(32_000), 24_000 / 4 / 7);
        assert_eq!(existing_paths_cap(8_000), 1);
    }

    #[test]
    fn transcript_paths_section_lists_siblings_with_current_first() {
        // C2：真实源形态 = sources/transcripts/*；注入裸 stem（C2 修复 + 可解析键）
        let paths = vec![
            "sources/transcripts/a-aaa.md".into(),
            "sources/transcripts/b-bbb.md".into(),
            "sources/raw/bk.md".into(), // 非 transcripts 命名空间不入
        ];
        let sec = transcript_paths_section(&paths, "sources/transcripts/a-aaa.md", 300);
        assert!(sec.contains("- a-aaa"), "{sec}");
        assert!(sec.contains("- b-bbb"), "{sec}");
        assert!(!sec.contains("sources/"), "{sec}");
        // 单源 job（无兄弟）→ 空串（M2）
        assert_eq!(transcript_paths_section(&["sources/transcripts/x-abc.md".into()], "sources/transcripts/x-abc.md", 300), "");
        // cap=1：兄弟被整体放弃（宁缺毋滥）
        assert_eq!(transcript_paths_section(&paths, "sources/transcripts/a-aaa.md", 1), "");
    }

    #[test]
    fn related_existing_paths_matches_and_merges_with_dedup() {
        // I1 修订后的形态：全量 (path,title) 对输入；中文名匹配中文标题页（title 字段）
        let pairs = vec![
            ("concepts/pre-class-preview-strategy.md".into(), "课前预习策略".into()),
            ("concepts/accuracy.md".into(), "Accuracy".into()),
            ("entities/mary.md".into(), "Mary".into()),
            ("concepts/zebra.md".into(), "Zebra".into()),
        ];
        let step1 = serde_json::json!({
            "concepts": [
                {"name": "Pre Class Preview Strategy"},
                {"name": "Accuracy"},
                {"name": "课前预习策略"}
            ],
            "entities": []
        });
        let nb = related_existing_paths(&step1, &pairs, 100);
        // 第三个中文名经 title 字段命中第一页（I1 修复的核心场景）；zebra/mary 不相关
        assert_eq!(nb, vec![
            "concepts/pre-class-preview-strategy.md".to_string(),
            "concepts/accuracy.md".to_string(),
        ]);
        // 合并去重：neighbors 优先、base 补位、截到 cap
        let base = base_paths_from_pairs(&pairs, 100);
        let merged = merge_paths(&base, &nb, 3);
        assert_eq!(merged, vec![
            "concepts/pre-class-preview-strategy.md".to_string(),
            "concepts/accuracy.md".to_string(),
            "entities/mary.md".to_string(),
        ]);
    }

    #[test]
    fn downgrade_unresolvable_links_keeps_resolvable_and_downtexts_rest() {
        let pairs = vec![
            ("concepts/pre-class-preview-strategy.md".into(), "课前预习策略".into()),
            ("entities/mary.md".into(), "Mary".into()),
        ];
        let idx = build_link_index(&pairs, &[("transcripts/self-abc.md".into(), String::new())]);
        let mut pages = vec![WikiPageInsert {
            path: "concepts/demo.md".into(),
            title: Some("Demo".into()),
            content: "可留 [[Mary]] [[pre-class-preview-strategy|预习]] [[self-abc]]；降级 [[ghost-link]] 与 [[ghost|幽灵]]。".into(),
            frontmatter: Default::default(),
            page_type: "concept".into(),
            sources: serde_json::json!([]),
            images: serde_json::json!([]),
        }];
        let n = downgrade_unresolvable_links(&mut pages, &idx);
        assert_eq!(n, 2, "{:?}", pages[0].content);
        let c = &pages[0].content;
        assert!(c.contains("[[Mary]]") && c.contains("[[pre-class-preview-strategy|预习]]") && c.contains("[[self-abc]]"), "{c}");
        assert!(c.contains("ghost-link") && !c.contains("[[ghost-link]]"), "{c}");
        assert!(c.contains("幽灵") && !c.contains("[[ghost|幽灵]]"), "{c}");
    }

    #[test]
    fn downgrade_links_in_str_merge_path_fences_and_bare_targets() {
        let pairs = vec![("concepts/tpr.md".into(), "全身反应法".into())];
        let idx = build_link_index(&pairs, &[]);
        let mut s = "见 [[TPR|全身反应]] 与 [[ghost-x.md|幽灵]]；裸 [[ghost-y]]。\n\n```md\n[[ghost-x.md|围栏内示例保留]]\n```\n".into();
        let n = downgrade_links_in_str(&mut s, &idx);
        assert_eq!(n, 2, "{s}");
        assert!(s.contains("[[TPR|全身反应]]"), "{s}");
        assert!(s.contains("与 幽灵；裸 ghost-y。"), "{s}");
        assert!(s.contains("[[ghost-x.md|围栏内示例保留]]"), "{s}");
        // 无 [[ 的正文零改动直返
        let mut plain = "没有链接的正文".into();
        assert_eq!(downgrade_links_in_str(&mut plain, &idx), 0);
        assert_eq!(plain, "没有链接的正文");
    }

    #[tokio::test]
    async fn step2_prompt_injects_existing_paths_section() {
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("---FILE: concepts/a.md ---\nx\n---END FILE---".into()),
            TokenDelta::Done,
        ])]);
        step2_generate_via(
            &provider,
            "sys",
            &step2_prompt(None),
            "src",
            &serde_json::json!({"entities": []}),
            &["concepts/a.md".to_string()],
            2000,
            &[],
            "src",
        )
        .await
        .unwrap();
        let content = provider.user_message_content(0);
        assert!(content.contains("REUSE its exact path"), "{content}");
        // r2 处方 A：命名空间分组格式
        assert!(content.contains("concepts: a"), "{content}");
    }

    // ── Task 2：step4 merge prompt + merge_pages_via ──

    #[tokio::test]
    async fn merge_pages_via_injects_framing_source_and_language() {
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("融合正文".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 100 },
            TokenDelta::Done,
        ])]);
        let out = merge_pages_via(&provider, Some("简体中文"), "raw/sources/bk/Ch01.md", "旧版", "新版")
            .await
            .unwrap();
        assert_eq!(out, "融合正文");
        let content = provider.user_message_content(0);
        assert!(content.contains("<existing>\n旧版\n</existing>"), "{content}");
        assert!(content.contains("<incoming>\n新版\n</incoming>"), "{content}");
        assert!(content.contains("raw/sources/bk/Ch01.md"), "{content}");
        assert!(content.contains("MUST be in 简体中文"), "{content}");
    }

    #[tokio::test]
    async fn merge_pages_via_rejects_truncated_output() {
        // 评审 C1：completion >= max_tokens 视为失败（调用方走整页回退）
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("half".into()),
            TokenDelta::Usage { prompt_tokens: 10, completion_tokens: 8000 },
            TokenDelta::Done,
        ])]);
        let err = merge_pages_via(&provider, None, "raw/a.md", "old", "new").await.unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
    }

    #[tokio::test]
    async fn merge_pages_via_rejects_empty_after_strip_thinking() {
        let provider = ScriptedProvider::new(vec![Ok(vec![
            TokenDelta::Text("<think>reasoning</think>".into()),
            TokenDelta::Done,
        ])]);
        let err = merge_pages_via(&provider, None, "raw/a.md", "old", "new").await.unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn merge_prompt_renders_language_rule_no_placeholder_left() {
        let p = merge_prompt(Some("简体中文"));
        assert!(p.contains("MUST be in 简体中文"), "{p}");
        assert!(!p.contains("{{"), "{p}");
        let e = merge_prompt(None);
        assert!(!e.contains("{{") && !e.contains("LANGUAGE RULE"), "{e}");
    }

    #[test]
    fn localized_picks_by_language() {
        assert_eq!(localized(Some("简体中文"), "中文文案", "en text"), "中文文案");
        assert_eq!(localized(Some("Chinese"), "zh", "en"), "zh");
        assert_eq!(localized(Some("ZH-CN"), "zh", "en"), "zh", "大小写不敏感");
        assert_eq!(localized(Some("English"), "zh", "en"), "en", "非中文语言 → 英文");
        assert_eq!(localized(None, "zh", "en"), "en", "NULL → 英文（原中性行为）");
    }

    #[test]
    fn render_reserved_pages_language_split() {
        let pages = vec![("concepts/a.md".to_string(), Some("A".to_string()))];
        let log_rows = vec![(
            "raw/a.md".to_string(),
            chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap(),
        )];
        let counts = vec![("concept".to_string(), 1i64)];

        // 无 language → 英文文案（zh-batch 前的原文恢复）
        let en = render_reserved_pages(None, &pages, &log_rows, 1, &counts);
        assert!(en[0].1.starts_with("# Project Index\n"), "{:?}", en[0].1);
        assert!(en[1].1.starts_with("# Ingestion Log\n"), "{:?}", en[1].1);
        assert!(en[2].1.starts_with("# Overview\n"), "{:?}", en[2].1);
        assert!(en[2].1.contains("**Total pages:** 1"), "{:?}", en[2].1);

        // 简体中文 → 现中文文案（zh-batch 行为保持）
        let zh = render_reserved_pages(Some("简体中文"), &pages, &log_rows, 1, &counts);
        assert!(zh[0].1.starts_with("# 页面索引\n"), "{:?}", zh[0].1);
        assert!(zh[1].1.starts_with("# 摄入日志\n"), "{:?}", zh[1].1);
        assert!(zh[2].1.starts_with("# 总览\n"), "{:?}", zh[2].1);
        assert!(zh[2].1.contains("**页面总数：** 1"), "{:?}", zh[2].1);

        // 条目行语言无关（页名/路径原样）
        assert!(zh[0].1.contains("- [A](concepts/a.md)"));
        assert!(zh[1].1.contains("- 1970-01-01 00:00: raw/a.md"), "{:?}", zh[1].1);
        // 路径固定带 wiki/ 前缀
        assert_eq!(zh[0].0, "wiki/index.md");
        assert_eq!(zh[1].0, "wiki/log.md");
        assert_eq!(zh[2].0, "wiki/overview.md");
    }

    // —— spec §4：并发度 clamp 1..=8（0/异常 → 1，超上限 → 8）——
    #[test]
    fn clamp_source_concurrency_bounds() {
        assert_eq!(clamp_source_concurrency(0), 1);
        assert_eq!(clamp_source_concurrency(1), 1);
        assert_eq!(clamp_source_concurrency(3), 3);
        assert_eq!(clamp_source_concurrency(8), 8);
        assert_eq!(clamp_source_concurrency(9), 8);
        assert_eq!(clamp_source_concurrency(usize::MAX), 8);
    }

    // —— spec §1 dispatch 去重（r1 控制器补项）：同 path 首现保留、保序 ——
    #[test]
    fn dedupe_targets_keeps_first_occurrence_ordered() {
        let paths = vec!["raw/a.md".to_string(), "raw/b.md".to_string(), "raw/a.md".to_string()];
        assert_eq!(dedupe_targets(&paths), vec!["raw/a.md".to_string(), "raw/b.md".to_string()]);
        assert_eq!(dedupe_targets(&[]), Vec::<String>::new());
    }

    // —— spec §2/D-2：进度 = 完成数*100/total.max(1)，total=0 恒 0 ——
    #[test]
    fn item_progress_formula_with_zero_total_guard() {
        assert_eq!(item_progress(0, 10), 0);
        assert_eq!(item_progress(3, 10), 30);
        assert_eq!(item_progress(10, 10), 100);
        assert_eq!(item_progress(0, 0), 0);
        assert_eq!(item_progress(2, 3), 66);
    }

    // —— spec §6：生成段计数不变量——只防"提前死"（Cancelled/JobError 提前 return，
    // 走到这里且短缺 = generator 异常终止，防残缺 job 静默 succeeded）
    #[test]
    fn verify_generator_completeness_flags_shortfall() {
        assert!(verify_generator_completeness(3, 3).is_ok());
        assert!(verify_generator_completeness(0, 0).is_ok());
        let err = verify_generator_completeness(1, 3).unwrap_err();
        assert!(err.to_string().contains("generator terminated early"));
    }

    // —— spec §1/C-1：① peek 三分支——Ok(false) 继续（None）、Ok(true) → Cancelled、
    // Err 原值 → JobError（transient 分类零漂移，防误映射为 Failed）
    #[test]
    fn peek_outcome_preserves_job_error_variant() {
        assert!(peek_outcome(Ok(false)).is_none());
        assert!(matches!(peek_outcome(Ok(true)), Some(Phase1Output::Cancelled)));
        let db_err = AppError::DatabaseError(sqlx::Error::ColumnNotFound("x".into()));
        match peek_outcome(Err(db_err)) {
            Some(Phase1Output::JobError(e)) => {
                assert!(matches!(e, AppError::DatabaseError(_)));
            }
            other => panic!("Err 必须映射为 JobError 变体，got {:?}", other.map(|_| ())),
        }
    }

    // —— reserved 页不进嵌入集（2026-11-30 根因修复）——wiki/index.md 每次 ingest
    // 全量重建（全库链接清单 ~3k chunks），曾随 collected 每次全嵌（oversized lone
    // group 路由每次白烧 bge-m3 中位约 74 s 且灌噪音向量）。不变量：reserved 三页
    // （精确路径）一律过滤。判定位同源于 embedding::is_reserved_page_path（2026-12-01
    // I-3：不变量本体在 embed_and_store 咽喉点，此处是 ingest 调用点的防御层与对账口径）。
    #[test]
    fn embed_eligible_excludes_wiki_prefix_pages() {
        let collected = vec![
            ("concepts/foo.md".to_string(), "c".to_string()),
            ("wiki/index.md".to_string(), "i".to_string()),
            ("entities/bar.md".to_string(), "e".to_string()),
            ("wiki/log.md".to_string(), "l".to_string()),
            ("wiki/overview.md".to_string(), "o".to_string()),
            ("clips/龚亚夫访谈-bf584551.md".to_string(), "k".to_string()),
        ];
        let out = embed_eligible_pages(&collected);
        let paths: Vec<&str> = out.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["concepts/foo.md", "entities/bar.md", "clips/龚亚夫访谈-bf584551.md"]);
    }

    #[test]
    fn embed_eligible_all_wiki_pages_yields_empty() {
        let collected = vec![
            ("wiki/index.md".to_string(), "i".to_string()),
            ("wiki/log.md".to_string(), "l".to_string()),
        ];
        assert!(embed_eligible_pages(&collected).is_empty());
    }

    #[test]
    fn embed_eligible_keeps_non_wiki_pages_verbatim() {
        let collected = vec![
            ("concepts/yan-fu.md".to_string(), "a".to_string()),
            ("notes/self-study-learner.md".to_string(), "b".to_string()),
        ];
        assert_eq!(embed_eligible_pages(&collected), collected);
    }

    /// R-M4 形态（2026-11-30 评审流程级存活变异）：若将来有人把 `collected.extend(reserved)`
    /// 加回尾段，防御层必须仍把 reserved 摘出去——reserved 追加在 collected 尾部时，
    /// 输出 = 原 collected 原序、不含任何 wiki/ 页。
    #[test]
    fn embed_eligible_defends_when_reserved_appended_to_collected() {
        let mut collected = vec![
            ("concepts/foo.md".to_string(), "c".to_string()),
            ("notes/bar.md".to_string(), "n".to_string()),
        ];
        let reserved = vec![
            ("wiki/index.md".to_string(), "i".to_string()),
            ("wiki/log.md".to_string(), "l".to_string()),
            ("wiki/overview.md".to_string(), "o".to_string()),
        ];
        collected.extend(reserved);
        assert_eq!(
            embed_eligible_pages(&collected),
            vec![
                ("concepts/foo.md".to_string(), "c".to_string()),
                ("notes/bar.md".to_string(), "n".to_string()),
            ],
        );
    }

    /// 判定位必须同源：ingest 的过滤与咽喉点 embed_and_store 的过滤用同一个函数——
    /// 两边口径一旦分叉（比如一侧改成按 wiki/ 前缀、另一侧仍精确三页），对账就会误报/漏报，
    /// research/review 的 wiki/ 内容页也会被一侧误摘。
    #[test]
    fn embed_eligible_shares_predicate_with_embedding_chokepoint() {
        for p in [
            "wiki/index.md",
            "wiki/log.md",
            "wiki/overview.md",
            "wiki/queries/research-x.md",
            "wiki/concepts/foo.md",
            "wiki/anything.md",
            "wikix/a.md",
            "clips/wiki/a.md",
            "notes/wiki.md",
        ] {
            let eligible = embed_eligible_pages(&[(p.to_string(), String::new())]);
            assert_eq!(
                eligible.is_empty(),
                crate::services::embedding::is_reserved_page_path(p),
                "{p}: ingest 过滤与咽喉点判定位分叉"
            );
        }
    }

    /// research / review 的 wiki/ 内容页必须仍进嵌入集（按前缀判会误摘——它们不在 ingest 的
    /// collected 里，但本函数的口径不得与咽喉点分叉）。
    #[test]
    fn embed_eligible_keeps_wiki_content_pages_that_are_not_reserved() {
        let collected = vec![
            ("wiki/queries/research-topic-x.md".to_string(), "r".to_string()),
            ("wiki/concepts/foo.md".to_string(), "c".to_string()),
        ];
        assert_eq!(embed_eligible_pages(&collected), collected);
    }
}
