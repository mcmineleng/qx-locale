//! # qx-locale
//!
//! 一套轻量本地化（i18n）库：TOML 作为源文件，MessagePack 作为二进制格式，
//! 运行时提供取文本、回退、别名、插值等能力。同时产出 **rlib**（Rust 原生）与
//! **cdylib**（C / FFI）两种形态。
//!
//! 设计不变量（任何实现不可违背）：
//! - 绝不 panic：所有失败返回 [`Error`]。
//! - 一律 UTF-8：不处理任何非 UTF-8 编码。
//! - 二进制 = MessagePack，源 = TOML，二者语义可逆（不保证字节级一致）。
//! - locale 与文件名解耦：section 名才是真正的 locale。
//! - `.locale` 不自述 locale/domain，由外部路径提供。
//!
//! ## 本次改造要点
//! - 去 Unix 专有逻辑：默认查找目录按平台区分（Windows: AppData/ProgramData；
//!   Unix: ~/.local/share 与 /usr/share）。
//! - 新增 [`get_system_locale`]：屏蔽平台差异获取系统语言（原样返回，不做别名映射）。
//! - locale 存取**保留编码后缀**（如 `zh_CN.UTF-8` 的 `.UTF-8`）；仅在做文件/表匹配时
//!   才剥离 `.encoding` 并规范化。
//! - 去掉“C 兜底翻译文件”支持：`[locale.C]` / `[locale.POSIX]` 不再产出 `.locale`，
//!   而是作为**内置硬编码表**由编码期返回（build.rs 嵌入调用方）。且 C 与 POSIX 标签
//!   二者至多出现一个。
//! - `get_text(key, domain, "C")` 不再走翻译文件；C/POSIX 由调用方按内置表自行硬编码。
//! - 新增**批量查询** `get_batch_text` / `thread_get_batch_text`（及 C FFI）：一次查多 key，
//!   变量支持 `global` + 按 key 覆盖（key 级优先）。
//! - 热路径性能优化：段展开改 `Cow<str>` + 纯字面量零拷贝快路径；`cur_key` 缓存进 Snapshot。
//!
//! 本文件为单主逻辑文件，按模块分区组织：
//! `err` `normalize` `system` `segment` `codec` `encode` `decode` `snapshot` `runtime` `batch` `ffi`。

// 说明：各子模块各自 `use` 所需类型；crate 根不保留全局 `use`，避免 unused 警告。

/// 当前 `.locale` 二进制格式版本。仅用于校验、拒绝坏数据。
pub const FORMAT_VERSION: u32 = 1;

/// 变量插值最大展开深度（防 `${var}` 值带回占位符造成的动态环）。
const MAX_EXPAND_DEPTH: usize = 64;

// ===========================================================================
// 错误处理
// ===========================================================================

pub mod err {
    use std::fmt;

    /// 全库统一错误类型。绝不 panic，一切失败都归结为 [`Error`]。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Error {
        /// locale 标签非法（非 snake_case 形态等）。
        InvalidLocale(String),
        /// domain 非法（空、含路径分隔符等）。
        InvalidDomain(String),
        /// key 非法（空等）。
        InvalidKey(String),
        /// TOML / 源解析失败。
        Parse(String),
        /// `.locale` 二进制格式损坏或版本不符。
        BadFormat(String),
        /// 检测到 `${locale}` 静态引用环（编码期）。
        RefCycle(String),
        /// 检测到运行期动态展开环 / 超深度。
        ExpandCycle(String),
        /// 同一 (locale, domain, key) 重复定义。
        DuplicateKey(String),
        /// 整条查找链（含 C 兜底）都找不到该 key。
        KeyNotFound(String),
        /// 文件 I/O 失败。
        Io(String),
        /// 线程局部视图未 enable 就调用了 thread_* API。
        ThreadNotEnabled,
        /// 插值时引用了未定义的变量名（**局部错误**：仅影响单个 key）。
        UndefinedVar(String),
        /// 内部错误：按需加载次数超限等实现内部状态异常（**非局部**，应整批失败）。
        Internal(String),
        /// 其他。
        Other(String),
    }

    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Error::InvalidLocale(s) => write!(f, "invalid locale: {s}"),
                Error::InvalidDomain(s) => write!(f, "invalid domain: {s}"),
                Error::InvalidKey(s) => write!(f, "invalid key: {s}"),
                Error::Parse(s) => write!(f, "parse error: {s}"),
                Error::BadFormat(s) => write!(f, "bad locale binary: {s}"),
                Error::RefCycle(s) => write!(f, "reference cycle: {s}"),
                Error::ExpandCycle(s) => write!(f, "expansion cycle: {s}"),
                Error::DuplicateKey(s) => write!(f, "duplicate key: {s}"),
                Error::KeyNotFound(s) => write!(f, "key not found: {s}"),
                Error::Io(s) => write!(f, "io error: {s}"),
                Error::ThreadNotEnabled => {
                    write!(f, "thread-local locale view not enabled; call thread_locale_enable()")
                }
                Error::UndefinedVar(s) => write!(f, "undefined var: {s}"),
                Error::Internal(s) => write!(f, "internal error: {s}"),
                Error::Other(s) => write!(f, "{s}"),
            }
        }
    }

    impl std::error::Error for Error {}
}

pub use err::Error;

/// 库内部 Result 别名。
pub type Result<T> = std::result::Result<T, Error>;

// ===========================================================================
// locale 规范化与校验
// ===========================================================================

pub mod normalize {
    use super::{Error, Result};

    /// 判断是否为合法 snake_case 形态的 locale 标签（大小写不敏感）。
    ///
    /// 合法：仅含 ASCII 字母、数字、`_`；**以字母起**；形如 `en`、`zh_CN`、`zh_Hans`。
    /// 不合法：含连字符 `-`、空、含其他符号、数字或 `_` 开头。
    pub fn is_snake_like(tag: &str) -> bool {
        if tag.is_empty() {
            return false;
        }
        let mut has_alnum = false;
        let mut first = true;
        for c in tag.chars() {
            match c {
                'a'..='z' | 'A'..='Z' => has_alnum = true,
                '0'..='9' | '_' => {
                    // 收紧：首字符必须是字母（此前 _foo / 9x 也能通过，与注释不符）
                    if first {
                        return false;
                    }
                    has_alnum = true;
                }
                _ => return false,
            }
            first = false;
        }
        has_alnum
    }

    /// 去掉编码后缀：`.UTF8`、`.GBK`、`.你妈` 等 `.xxx` 整体丢弃，只保留点号前的部分。
    pub fn strip_encoding_suffix(tag: &str) -> &str {
        match tag.find('.') {
            Some(i) => &tag[..i],
            None => tag,
        }
    }

    /// 按**第一个** `.` 分割出 (base, encoding后缀)。后缀保留原样（含大小写、任意字符）。
    ///
    /// 例：`zh_CN.UTF-8` -> (`zh_CN`, Some(`UTF-8`))；`zh_CN.你妈` -> (`zh_CN`, Some(`你妈`))；
    /// `en` -> (`en`, None)。
    pub fn split_suffix(tag: &str) -> (&str, Option<&str>) {
        match tag.find('.') {
            Some(i) => (&tag[..i], Some(&tag[i + 1..])),
            None => (tag, None),
        }
    }

    /// 严格规范化（用于 TOML 内的标签 / 编码期）：
    /// - 只允许 `_`，不允许 `-`（见到 `-` 直接报错）。
    /// - 去编码后缀、转小写。
    /// 返回**不含后缀**的匹配键。
    pub fn normalize_strict(tag: &str) -> Result<String> {
        let stripped = strip_encoding_suffix(tag.trim());
        if stripped.is_empty() {
            return Err(Error::InvalidLocale(tag.to_string()));
        }
        if stripped.contains('-') {
            return Err(Error::InvalidLocale(format!("{tag}: hyphen not allowed in config, use '_'")));
        }
        if !is_snake_like(stripped) {
            return Err(Error::InvalidLocale(tag.to_string()));
        }
        Ok(stripped.to_lowercase())
    }

    /// 宽松规范化（用于 `set_locale` 入参、匹配键）：
    /// - `-` 与 `_` 等价（统一成 `_`）。
    /// - 大小写不敏感（转小写）。
    /// - 忽略编码后缀。
    /// 返回**不含后缀**的匹配键。
    pub fn normalize_loose(tag: &str) -> Result<String> {
        let stripped = strip_encoding_suffix(tag.trim());
        if stripped.is_empty() {
            return Err(Error::InvalidLocale(tag.to_string()));
        }
        let replaced = stripped.replace('-', "_");
        if !is_snake_like(&replaced) {
            return Err(Error::InvalidLocale(tag.to_string()));
        }
        Ok(replaced.to_lowercase())
    }

    /// 匹配键：去编码后缀 + 规范化（`-`→`_`，小写）。
    /// 用于**文件名与内存表的查找**，保证 `zh-CN.UTF-8`、`zh_cn.gbk` 都命中 `zh_cn`。
    pub fn match_key(tag: &str) -> Result<String> {
        let (base, _) = split_suffix(tag.trim());
        normalize_loose(base)
    }

    /// 规范 id：主体规范化（`-`→`_`，小写）但**保留编码后缀原样**。
    /// 用于 `set_locale` / `get_locale` 的存取与显示，使 `get_locale()` 能原样带回 `.UTF-8`。
    ///
    /// 例：`zh-CN.UTF-8` -> `zh_cn.UTF-8`；`en` -> `en`；`C` -> `c`。
    pub fn canonical(tag: &str) -> Result<String> {
        let t = tag.trim();
        if t.is_empty() {
            return Err(Error::InvalidLocale(t.to_string()));
        }
        let (base, suffix) = split_suffix(t);
        let base_n = normalize_loose(base)?;
        Ok(match suffix {
            Some(s) if !s.is_empty() => format!("{base_n}.{s}"),
            _ => base_n,
        })
    }

    /// 是否为 C / POSIX 伪 locale（匹配键口径）。此类 locale 不做翻译文件，走内置硬编码表。
    pub fn is_builtin_key(match_key: &str) -> bool {
        matches!(match_key, "c" | "posix")
    }
}

// ===========================================================================
// 系统 locale 探测（屏蔽平台差异）
// ===========================================================================

pub mod system {
    /// 获取系统 locale 的**原始字符串**：不做任何别名映射、保留 `.encoding`、保留大小写。
    ///
    /// - Unix/Linux 优先级：`LANGUAGE`(取冒号首段) > `LC_ALL` > `LC_MESSAGES` > `LANG`。
    /// - Windows：环境变量 `LANGUAGE`/`LC_ALL`/`LANG` 优先；否则调用 Win32
    ///   `GetUserDefaultLocaleName`（如 `zh-CN`，转换为 `zh_CN`）。
    ///
    /// 变量不存在、为空或全为空白时视为“未设置”，继续向下查找；全部缺失返回 `None`。
    /// 返回值可能为 `C` / `POSIX`（按系统原样），调用方据此自行硬编码。
    pub fn get_system_locale() -> Option<String> {
        raw_system_locale()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// 系统提供的 fallback 顺序（用于自动填充 `fallback_order`）。
    ///
    /// 主要来自 `LANGUAGE` 的冒号分隔序列（如 `aa_AA:bb_BB` -> `[aa_aa, bb_bb]`）。
    /// 若无法得到则为空。返回值已做匹配键规范化（小写、`_`，去后缀）。
    pub fn system_fallback_order() -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(v) = std::env::var("LANGUAGE") {
            for seg in v.split(':') {
                let s = seg.trim();
                if s.is_empty() {
                    continue;
                }
                if let Ok(m) = super::normalize::match_key(s) {
                    if !out.contains(&m) {
                        out.push(m);
                    }
                }
            }
        }
        out
    }

    #[cfg(unix)]
    fn raw_system_locale() -> Option<String> {
        // LANGUAGE 可能是 "aa_AA:bb_BB"，取第 1 段作为主 locale。
        if let Ok(v) = std::env::var("LANGUAGE") {
            if let Some(first) = v.split(':').map(|s| s.trim()).find(|s| !s.is_empty()) {
                return Some(first.to_string());
            }
        }
        for key in &["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(v) = std::env::var(key) {
                if !v.trim().is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }

    #[cfg(windows)]
    fn raw_system_locale() -> Option<String> {
        // 环境变量优先（与 Unix 口径一致，便于交叉配置）。
        if let Ok(v) = std::env::var("LANGUAGE") {
            if let Some(first) = v.split(':').map(|s| s.trim()).find(|s| !s.is_empty()) {
                return Some(first.to_string());
            }
        }
        for key in &["LC_ALL", "LANG"] {
            if let Ok(v) = std::env::var(key) {
                if !v.trim().is_empty() {
                    return Some(v);
                }
            }
        }
        // 回退到 Win32 API：GetUserDefaultLocaleName 形如 "zh-CN"。
        unsafe {
            let mut buf = [0u16; 85]; // LOCALE_NAME_MAX_LENGTH = 85
            let len = GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32);
            if len > 0 {
                let s = String::from_utf16_lossy(&buf[..len as usize]);
                let replaced = s.replace('-', "_");
                if !replaced.trim().is_empty() {
                    return Some(replaced);
                }
            }
        }
        None
    }
}

#[cfg(windows)]
unsafe extern "system" {
    fn GetUserDefaultLocaleName(lpLocaleName: *mut u16, cchLocaleName: i32) -> i32;
}

// ===========================================================================
// 文本段模型与词法扫描
// ===========================================================================

pub mod segment {
    use super::{Error, Result};

    /// 一个文本段。文本不存为裸串，而存为结构化段列表。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Segment {
        /// 字面量文本。
        Literal(String),
        /// `${var:name}` 变量占位，记录变量名。
        Var(String),
        /// `${locale:key}` locale 引用，记录目标 key（不内联其值）。
        LocaleRef(String),
    }

    impl Segment {
        pub fn literal(s: impl Into<String>) -> Segment {
            Segment::Literal(s.into())
        }
    }

    /// 词法扫描：把一段 TOML/源文本消费转义、拆成段列表。
    ///
    /// 转义在编码期消费：`\$` -> 字面 `$`、`\\` -> 字面 `\`。
    /// 只有未被转义的 `$` 才触发占位符识别。`${...}` 内形如 `${var:name}`、`${locale:key}`。
    pub fn scan(text: &str) -> Result<Vec<Segment>> {
        // 按 Unicode 字符遍历（不是字节！）：ASCII 的 \ $ { } 在 UTF-8 中不会与
        // 多字节字符的续字节冲突，故按 char 扫描既正确又安全；若按字节 push
        // (b as char) 会把中文等多字节字符拆成乱码（如 "测试" -> "æµè¯"）。
        let chars: Vec<char> = text.chars().collect();
        let mut segs: Vec<Segment> = Vec::new();
        let mut lit = String::new();
        let mut i = 0;
        let len = chars.len();

        while i < len {
            let c = chars[i];
            if c == '\\' {
                // 转义下一字符，使其变回字面量
                if i + 1 < len {
                    let n = chars[i + 1];
                    i += 2;
                    // 支持常见转义：\$ \\ \n \t \r；未知的按“反斜杠+字符”字面处理
                    match n {
                        '$' => lit.push('$'),
                        '\\' => lit.push('\\'),
                        'n' => lit.push('\n'),
                        't' => lit.push('\t'),
                        'r' => lit.push('\r'),
                        other => {
                            lit.push('\\');
                            lit.push(other);
                        }
                    }
                } else {
                    // 末尾孤立反斜杠，按字面处理
                    lit.push('\\');
                    i += 1;
                }
            } else if c == '$' && i + 1 < len && chars[i + 1] == '{' {
                // 占位符起点：先把累积字面量落段
                if !lit.is_empty() {
                    segs.push(Segment::Literal(std::mem::take(&mut lit)));
                }
                // 找到匹配的 '}'，其间内容为占位符体
                let mut j = i + 2;
                let mut inner = String::new();
                let mut closed = false;
                while j < len {
                    let cj = chars[j];
                    if cj == '}' {
                        closed = true;
                        break;
                    }
                    inner.push(cj);
                    j += 1;
                }
                if !closed {
                    return Err(Error::Parse(format!("unterminated placeholder in: {text}")));
                }
                let seg = parse_placeholder(&inner)?;
                segs.push(seg);
                i = j + 1;
            } else {
                lit.push(c);
                i += 1;
            }
        }
        if !lit.is_empty() {
            segs.push(Segment::Literal(lit));
        }
        Ok(segs)
    }

    fn parse_placeholder(inner: &str) -> Result<Segment> {
        let inner = inner.trim();
        if let Some(rest) = inner.strip_prefix("var:") {
            let name = rest.trim();
            if name.is_empty() {
                return Err(Error::Parse("empty ${var:} name".into()));
            }
            Ok(Segment::Var(name.to_string()))
        } else if let Some(rest) = inner.strip_prefix("locale:") {
            let key = rest.trim();
            if key.is_empty() {
                return Err(Error::Parse("empty ${locale:} key".into()));
            }
            Ok(Segment::LocaleRef(key.to_string()))
        } else {
            Err(Error::Parse(format!("unknown placeholder: ${{{inner}}}")))
        }
    }

    /// 把段列表还原为 TOML 文本（解码用）。
    ///
    /// 字面量段若外观形如 `${...}`，须重新加转义写成 `\${...}`，否则再次 encode 会被误判为活占位符。
    pub fn segments_to_text(segs: &[Segment]) -> String {
        let mut out = String::new();
        for s in segs {
            match s {
                Segment::Literal(t) => {
                    for ch in t.chars() {
                        match ch {
                            '\\' => out.push_str("\\\\"),
                            '$' => out.push_str("\\$"),
                            _ => out.push(ch),
                        }
                    }
                }
                Segment::Var(name) => {
                    out.push_str("${var:");
                    out.push_str(name);
                    out.push('}');
                }
                Segment::LocaleRef(key) => {
                    out.push_str("${locale:");
                    out.push_str(key);
                    out.push('}');
                }
            }
        }
        out
    }

    /// 段列表是否全为字面量（无任何变量 / locale 引用）。
    /// 热路径快判定：纯字面量条目可零拷贝返回，免去 clone 段树与字符串拼接。
    pub fn is_all_literal(segs: &[Segment]) -> bool {
        segs.iter().all(|s| matches!(s, Segment::Literal(_)))
    }
}

// ===========================================================================
// 编解码：二进制 <-> 段表
// 二进制 = MessagePack，采用第三方轻量库 `rmp`（纯 Rust、~32KB、无 serde、no-std）。
// 文件布局（.locale，不自述 locale/domain）：
//   map { "version" => u32(FORMAT_VERSION),
//         "entries" => map<str, array<[type:str, value:str]>> }
// 段 type: "lit" 字面量 | "var" 变量占位 | "ref" locale 引用。
// ===========================================================================

pub mod codec {
    use super::segment::Segment;
    use super::{Error, Result, FORMAT_VERSION};
    use std::collections::HashMap;

    /// 把 entries(key -> 段列表) 编码为 `.locale` 二进制（MessagePack，经 rmp）。
    pub fn encode_entries(entries: &HashMap<String, Vec<Segment>>) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        // 顶层 map：2 项（version, entries）
        rmp::encode::write_map_len(&mut buf, 2).map_err(mp_err)?;
        rmp::encode::write_str(&mut buf, "version").map_err(mp_err)?;
        rmp::encode::write_u32(&mut buf, FORMAT_VERSION).map_err(mp_err)?;
        rmp::encode::write_str(&mut buf, "entries").map_err(mp_err)?;
        rmp::encode::write_map_len(&mut buf, entries.len() as u32).map_err(mp_err)?;
        for (k, segs) in entries {
            rmp::encode::write_str(&mut buf, k).map_err(mp_err)?;
            rmp::encode::write_array_len(&mut buf, segs.len() as u32).map_err(mp_err)?;
            for s in segs {
                // 每段定长 2 元数组：[type, value]
                rmp::encode::write_array_len(&mut buf, 2).map_err(mp_err)?;
                match s {
                    Segment::Literal(t) => {
                        rmp::encode::write_str(&mut buf, "lit").map_err(mp_err)?;
                        rmp::encode::write_str(&mut buf, t).map_err(mp_err)?;
                    }
                    Segment::Var(n) => {
                        rmp::encode::write_str(&mut buf, "var").map_err(mp_err)?;
                        rmp::encode::write_str(&mut buf, n).map_err(mp_err)?;
                    }
                    Segment::LocaleRef(kk) => {
                        rmp::encode::write_str(&mut buf, "ref").map_err(mp_err)?;
                        rmp::encode::write_str(&mut buf, kk).map_err(mp_err)?;
                    }
                }
            }
        }
        Ok(buf)
    }

    /// 把 `.locale` 二进制解码为 entries(key -> 段列表)。校验版本。
    pub fn decode_entries(bytes: &[u8]) -> Result<HashMap<String, Vec<Segment>>> {
        let mut cur = bytes;
        let top_len = rmp::decode::read_map_len(&mut cur).map_err(mp_err)?;
        if top_len < 2 {
            return Err(Error::BadFormat("top map too small".into()));
        }
        let mut version: Option<u32> = None;
        let mut out: Option<HashMap<String, Vec<Segment>>> = None;

        for _ in 0..top_len {
            let key = read_str(&mut cur)?;
            match key.as_str() {
                "version" => {
                    version = Some(rmp::decode::read_u32(&mut cur).map_err(mp_err)?);
                }
                "entries" => {
                    let n = rmp::decode::read_map_len(&mut cur).map_err(mp_err)?;
                    let mut map: HashMap<String, Vec<Segment>> = HashMap::new();
                    for _ in 0..n {
                        let k = read_str(&mut cur)?;
                        let seg_count = rmp::decode::read_array_len(&mut cur).map_err(mp_err)?;
                        let mut segs = Vec::with_capacity(seg_count as usize);
                        for _ in 0..seg_count {
                            let pair_len = rmp::decode::read_array_len(&mut cur).map_err(mp_err)?;
                            if pair_len != 2 {
                                return Err(Error::BadFormat("seg tuple len != 2".into()));
                            }
                            let ty = read_str(&mut cur)?;
                            let val = read_str(&mut cur)?;
                            let seg = match ty.as_str() {
                                "lit" => Segment::Literal(val),
                                "var" => Segment::Var(val),
                                "ref" => Segment::LocaleRef(val),
                                other => {
                                    return Err(Error::BadFormat(format!("unknown seg type {other}")))
                                }
                            };
                            segs.push(seg);
                        }
                        map.insert(k, segs);
                    }
                    out = Some(map);
                }
                _ => return Err(Error::BadFormat(format!("unknown top key: {key}"))),
            }
        }

        let ver = version.ok_or_else(|| Error::BadFormat("missing version".into()))?;
        if ver != FORMAT_VERSION {
            return Err(Error::BadFormat(format!(
                "unsupported format version {ver}, expected {FORMAT_VERSION}"
            )));
        }
        out.ok_or_else(|| Error::BadFormat("missing entries".into()))
    }

    /// 读取一个 MessagePack str，返回拥有的 String。
    fn read_str(cur: &mut &[u8]) -> Result<String> {
        let len = rmp::decode::read_str_len(cur).map_err(mp_err)? as usize;
        if cur.len() < len {
            return Err(Error::BadFormat("truncated str".into()));
        }
        let s = std::str::from_utf8(&cur[..len])
            .map_err(|_| Error::BadFormat("invalid utf-8".into()))?;
        let owned = s.to_string();
        *cur = &cur[len..];
        Ok(owned)
    }

    fn mp_err<E: std::fmt::Display>(e: E) -> Error {
        Error::BadFormat(format!("msgpack: {e}"))
    }
}

// ===========================================================================
// 编码（构建期）：TOML -> .locale
// ===========================================================================

pub mod encode {
    use super::normalize;
    use super::segment;
    use super::{codec, Error, Result};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    /// 解析后的统一 AST：locale(匹配键) -> key -> 段列表。
    type Ast = HashMap<String, HashMap<String, Vec<segment::Segment>>>;

    /// 一个 locale 的编码产物：`locale` 为匹配键（小写、`_`、无编码后缀），
    /// `mp` 为 MessagePack 二进制（`.locale` 内容）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct LocaleBlob {
        pub locale: String,
        pub mp: Vec<u8>,
    }

    /// 编码结果：
    /// - `blobs`：每个 locale（含 `[alias]` 展开出的别名）一个 [`LocaleBlob`]，
    ///   顺序为：实体 locale 按名字排序，别名按其目标排序在后。
    /// - `builtin`：C/POSIX 伪 locale 的“内置硬编码表”(key -> 已还原文本)，
    ///   无论来源是 `[locale.C]` 还是 `[locale.POSIX]`，都并入同一张表（不区分）。
    ///   build.rs 可经 [`render_builtin_rs`] 生成 Rust 源码嵌入调用方。
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct EncodeResult {
        pub blobs: Vec<LocaleBlob>,
        pub builtin: HashMap<String, String>,
    }

    /// 编码 TOML 源 -> 内存中的二进制表包。
    ///
    /// 入参：`toml_sources` 为任意份 TOML 源文本（多份按序合并，同 locale+key
    /// 重复定义报 [`Error::DuplicateKey`]）。
    ///
    /// 出参：[`EncodeResult::blobs`] 为 `Vec<LocaleBlob>`（即 `[{locale, mp}]`）；
    /// C/POSIX 不产 blob，走 [`EncodeResult::builtin`]。
    /// 别名展开为实体 blob（完整拷贝）。
    ///
    /// 不再落盘、不再绑定 domain：调用方自行决定文件名与存放位置
    /// （运行期 `domain` 只影响查找时的 `<locale>/<domain>.locale` 文件名）。
    pub fn encode_locale(toml_sources: &[&str]) -> Result<EncodeResult> {
        encode_inner(toml_sources)
    }


    fn encode_inner(toml_sources: &[&str]) -> Result<EncodeResult> {
        let raw: Vec<(String, String)> = toml_sources
            .iter()
            .enumerate()
            .map(|(i, src)| (format!("<mem{i}>"), src.to_string()))
            .collect();

        let mut ast: Ast = HashMap::new();
        let mut aliases: Vec<(String, String)> = Vec::new();
        // key 出现来源追踪，用于同 key 冲突检测
        let mut key_origin: HashMap<(String, String), String> = HashMap::new();
        // 内置 C/POSIX 硬编码表（不区分来源，同名合并）
        let mut builtin: HashMap<String, String> = HashMap::new();
        // 记录已见过的内置伪 locale 类型（"c" 或 "posix"），二者至多一个
        let mut builtin_kind: Option<String> = None;

        for (origin, content) in raw {
            let table: toml::Table = toml::from_str(&content).map_err(|e| Error::Parse(format!("{origin}: {e}")))?;
            for (top_key, top_val) in table {
                match top_key.as_str() {
                    "locale" => {
                        let loc_tbl = top_val.as_table().ok_or_else(|| Error::Parse(format!("{origin}: [locale] must be a table")))?;
                        for (loc_tag, loc_body) in loc_tbl {
                            let mkey = normalize::match_key(loc_tag)?;
                            let kv = loc_body.as_table().ok_or_else(|| Error::Parse(format!("{origin}: [locale.{loc_tag}] must be a table")))?;

                            // C / POSIX：不产 blob，收集为内置硬编码表。
                            if normalize::is_builtin_key(&mkey) {
                                if let Some(prev) = builtin_kind.as_deref() {
                                    if prev != mkey {
                                        return Err(Error::Parse(format!(
                                            "{origin}: [locale.C] and [locale.POSIX] are mutually exclusive; only one may be defined"
                                        )));
                                    }
                                }
                                builtin_kind = Some(mkey.clone());
                                for (k, v) in kv {
                                    let val = v.as_str().ok_or_else(|| Error::Parse(format!("{origin}: C/POSIX.{k} must be a string")))?;
                                    let segs = segment::scan(val)?;
                                    let text = segment::segments_to_text(&segs);
                                    builtin.insert(k.clone(), text);
                                }
                                continue;
                            }

                            // 普通 locale：严格校验标签（配置期不允许 '-'）。
                            let loc = normalize::normalize_strict(loc_tag)?;
                            let entry = ast.entry(loc.clone()).or_default();
                            for (k, v) in kv {
                                let val = v.as_str().ok_or_else(|| Error::Parse(format!("{origin}: {loc}.{k} must be a string")))?;
                                let segs = segment::scan(val)?;
                                let dkey = (loc.clone(), k.clone());
                                if let Some(prev) = key_origin.get(&dkey) {
                                    return Err(Error::DuplicateKey(format!("key '{k}' in locale '{loc}' defined in both {prev} and {origin}")));
                                }
                                key_origin.insert(dkey, origin.clone());
                                entry.insert(k.clone(), segs);
                            }
                        }
                    }
                    "alias" => {
                        let a_tbl = top_val.as_table().ok_or_else(|| Error::Parse("[alias] must be a table".to_string()))?;
                        for (a, b) in a_tbl {
                            let av = b.as_str().ok_or_else(|| Error::Parse(format!("alias {a} target must be string")))?;
                            aliases.push((a.clone(), av.to_string()));
                        }
                    }
                    other => return Err(Error::Parse(format!("{origin}: unknown top-level '{other}'"))),
                }
            }
        }

        // 静态检测 ${locale:key} 引用环（含自引用）
        detect_ref_cycles(&ast)?;

        // 校验别名链无环
        let resolved_alias = resolve_aliases(&aliases)?;

        let mut blobs: Vec<LocaleBlob> = Vec::new();
        let mut locales: Vec<&String> = ast.keys().collect();
        locales.sort();
        for loc in locales {
            let entries = &ast[loc];
            blobs.push(LocaleBlob { locale: loc.clone(), mp: codec::encode_entries(entries)? });
        }

        // 展开别名：实体完整拷贝（同一目标只编码一次）
        let mut alias_pairs = resolved_alias;
        alias_pairs.sort();
        for (alias_name, target_loc) in alias_pairs {
            if let Some(src_entries) = ast.get(&target_loc) {
                let mp = codec::encode_entries(src_entries)?;
                blobs.push(LocaleBlob { locale: alias_name, mp });
            }
        }

        Ok(EncodeResult { blobs, builtin })
    }

    /// 生成嵌入调用方的 Rust 源码：一个按 key 查内置（C/POSIX）字符串的函数。
    ///
    /// 生成形如：
    /// ```text
    /// pub fn qx_builtin(key: &str) -> Option<&'static str> { match key { ... => Some(...), _ => None } }
    /// ```
    /// build.rs 可把返回值写入 `$OUT_DIR/builtin.rs`，调用方 `include!` 进来；
    /// 当运行期 locale 为 C/POSIX 时，直接用该表硬编码取值，而不查翻译文件。
    pub fn render_builtin_rs(builtin: &HashMap<String, String>, fn_name: &str) -> String {
        let mut s = String::new();
        s.push_str("// @generated by qx-locale build script. DO NOT EDIT.\n");
        s.push_str("#![allow(clippy::all)]\n");
        s.push_str(&format!(
            "pub fn {}(key: &str) -> Option<&'static str> {{\n",
            fn_name
        ));
        s.push_str("    match key {\n");
        let mut keys: Vec<_> = builtin.keys().cloned().collect();
        keys.sort();
        for k in &keys {
            let v = &builtin[k];
            s.push_str(&format!("        {} => Some({}),\n", rust_str_lit(k), rust_str_lit(v)));
        }
        s.push_str("        _ => None,\n    }\n}\n");
        s
    }

    /// 生成 Rust 字符串字面量（含转义）。
    fn rust_str_lit(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        o.push('"');
        for ch in s.chars() {
            match ch {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }

    /// 解析别名链，返回 (别名规范化名 -> 目标真实locale规范化名)。检测环。
    fn resolve_aliases(aliases: &[(String, String)]) -> Result<Vec<(String, String)>> {
        // 原始映射（保持用户写法，规范化键）
        let mut map: HashMap<String, String> = HashMap::new();
        for (a, b) in aliases {
            let an = normalize::normalize_loose(a).or_else(|_| normalize::normalize_strict(a))?;
            map.insert(an, b.clone());
        }
        let mut out = Vec::new();
        for a_norm in map.keys().cloned().collect::<Vec<_>>() {
            let mut seen = HashSet::new();
            let mut cur = a_norm.clone();
            // loop 直接返回解析到的真实 locale，避免无用中间绑定
            let real = loop {
                if seen.contains(&cur) {
                    return Err(Error::RefCycle(format!("alias cycle at '{cur}'")));
                }
                seen.insert(cur.clone());
                match map.get(&cur) {
                    Some(next) => {
                        let nn = normalize::normalize_loose(next).or_else(|_| normalize::normalize_strict(next))?;
                        if map.contains_key(&nn) {
                            cur = nn; // 继续链
                        } else {
                            break nn;
                        }
                    }
                    None => break cur.clone(),
                }
            };
            if real != a_norm {
                out.push((a_norm, real));
            }
        }
        Ok(out)
    }

    /// 检测 ${locale:key} 静态引用环。
    fn detect_ref_cycles(ast: &Ast) -> Result<()> {
        for (loc, entries) in ast {
            for key in entries.keys() {
                let mut stack = Vec::new();
                let mut visiting = HashSet::new();
                dfs_ref(loc, key, ast, &mut stack, &mut visiting)?;
            }
        }
        Ok(())
    }

    fn dfs_ref<'a>(
        loc: &'a str, key: &'a str, ast: &'a Ast,
        stack: &mut Vec<String>, visiting: &mut HashSet<(String, String)>,
    ) -> Result<()> {
        let node = (loc.to_string(), key.to_string());
        if visiting.contains(&node) {
            let mut chain = stack.clone();
            chain.push(format!("{loc}:{key}"));
            return Err(Error::RefCycle(format!("{}", chain.join(" -> "))));
        }
        let segs = match ast.get(loc).and_then(|m| m.get(key)) {
            Some(s) => s,
            None => return Ok(()), // 引用可能指向其他 locale 的 key，跨 locale 不在静态环内强制解析
        };
        visiting.insert(node.clone());
        stack.push(format!("{loc}:{key}"));
        for s in segs {
            if let segment::Segment::LocaleRef(target) = s {
                // 仅在同一 locale 内做静态环检测（跨 locale 的静态环极少，且可逆性优先）
                dfs_ref(loc, target, ast, stack, visiting)?;
            }
        }
        stack.pop();
        visiting.remove(&node);
        Ok(())
    }
}

// ===========================================================================
// 解码（构建期）：.locale -> TOML
// ===========================================================================

pub mod decode {
    use super::codec;
    use super::encode::LocaleBlob;
    use super::segment;
    use super::{Error, Result};
    use std::collections::HashMap;
    use std::path::Path;

    /// 从 .locale 路径推断 (locale, domain)。
    /// 路径形如 `.../<locale>/<domain>.locale`。locale 取目录名并做严格规范化。
    pub fn infer_locale_domain(path: &str) -> Result<(String, String)> {
        let p = Path::new(path);
        let file = p.file_name().and_then(|s| s.to_str()).ok_or_else(|| Error::Other(format!("bad path {path}")))?;
        let domain = file.strip_suffix(".locale").ok_or_else(|| Error::Other(format!("not a .locale file: {path}")))?;
        if domain.is_empty() { return Err(Error::InvalidDomain(domain.to_string())); }
        let parent = p.parent().and_then(|s| s.file_name()).and_then(|s| s.to_str()).ok_or_else(|| Error::Other(format!("no locale dir in {path}")))?;
        let locale = super::normalize::normalize_strict(parent)?;
        Ok((locale, domain.to_string()))
    }

    /// 解码输出模式。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        /// 单文件：所有 locale + alias 挤进一个文件。
        SingleFile,
        /// 分离：<lang>.toml 每个语言一个 + alias.toml（如有）。
        Split,
        /// 语言合并 + alias 分离：一个语言文件 + alias.toml。
        LangMergedAliasSplit,
    }

    /// 解码多个 .locale 文件。mode 决定输出形态。
    /// out：单文件模式为文件路径；其他模式为目录路径。
    pub fn decode_locale_file(paths: &[&str], mode: Mode, out: &str) -> Result<Vec<String>> {
        // locale -> (key -> segs)
        let mut by_locale: HashMap<String, HashMap<String, Vec<segment::Segment>>> = HashMap::new();
        for p in paths {
            let (loc, _domain) = infer_locale_domain(p)?;
            let bytes = std::fs::read(p).map_err(|e| Error::Io(format!("{p}: {e}")))?;
            let entries = codec::decode_entries(&bytes)?;
            let e = by_locale.entry(loc).or_default();
            for (k, v) in entries { e.insert(k, v); }
        }
        emit(by_locale, mode, out)
    }

    /// 解码“表包” -> 裸 TOML 文本。
    ///
    /// 入参：`blobs` 为 `&[{locale, mp}]`（与 [`encode_locale`] 的
    /// `EncodeResult::blobs` 同构，可直接喂回）。
    /// 出参：TOML 源文本（`[locale.xx]` 段，按 locale 排序；段内 key 排序）。
    ///
    /// 多个 blob 的 locale 相同则合并（后出现的 key 覆盖先前的）；
    /// 不落盘、不写文件，调用方自行处理输出。
    pub fn decode_locale(blobs: &[LocaleBlob]) -> Result<String> {
        let mut by_locale: HashMap<String, HashMap<String, Vec<segment::Segment>>> = HashMap::new();
        for b in blobs {
            let loc = super::normalize::normalize_strict(&b.locale)?;
            let entries = codec::decode_entries(&b.mp)?;
            by_locale.entry(loc).or_default().extend(entries);
        }
        Ok(render_toml(&by_locale))
    }

    fn emit(by_locale: HashMap<String, HashMap<String, Vec<segment::Segment>>>, mode: Mode, out: &str) -> Result<Vec<String>> {
        let mut written = Vec::new();
        match mode {
            Mode::SingleFile => {
                let doc = render_toml(&by_locale);
                std::fs::write(out, doc).map_err(|e| Error::Io(e.to_string()))?;
                written.push(out.to_string());
            }
            Mode::Split | Mode::LangMergedAliasSplit => {
                std::fs::create_dir_all(out).map_err(|e| Error::Io(e.to_string()))?;
                let mut locales: Vec<_> = by_locale.keys().cloned().collect();
                locales.sort();
                for loc in locales {
                    let entries = &by_locale[&loc];
                    let mut doc = String::new();
                    doc.push_str(&format!("[locale.{loc}]\n"));
                    let mut keys: Vec<_> = entries.keys().cloned().collect();
                    keys.sort();
                    for k in keys {
                        let text = segment::segments_to_text(&entries[&k]);
                        doc.push_str(&format!("{} = {}\n", toml_key(&k), toml_str(&text)));
                    }
                    let file = Path::new(out).join(format!("{loc}.toml"));
                    std::fs::write(&file, doc).map_err(|e| Error::Io(e.to_string()))?;
                    written.push(file.to_string_lossy().into_owned());
                }
            }
        }
        Ok(written)
    }

    /// 把 locale -> (key -> segs) 渲染成 TOML 文本（[locale.xx] 段，locale/key 均排序）。
    fn render_toml(
        by_locale: &HashMap<String, HashMap<String, Vec<segment::Segment>>>,
    ) -> String {
        let mut doc = String::new();
        let mut locales: Vec<_> = by_locale.keys().cloned().collect();
        locales.sort();
        for loc in locales {
            doc.push_str(&format!("[locale.{loc}]\n"));
            let entries = &by_locale[&loc];
            let mut keys: Vec<_> = entries.keys().cloned().collect();
            keys.sort();
            for k in keys {
                let text = segment::segments_to_text(&entries[&k]);
                doc.push_str(&format!("{} = {}\n", toml_key(&k), toml_str(&text)));
            }
            doc.push('\n');
        }
        doc
    }

    /// key 含点号必须用引号包裹。
    fn toml_key(k: &str) -> String {
        if k.contains('.') || k.contains(' ') { format!("\"{k}\"") } else { k.to_string() }
    }
    /// TOML 基本字符串转义。
    fn toml_str(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        o.push('"');
        for ch in s.chars() {
            match ch {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }
}

// ===========================================================================
// 快照（CoW）与全局/线程局部状态
// ===========================================================================

mod snapshot {
    use super::normalize;
    use super::segment::Segment;
    use super::system;
    use super::{codec, Error, Result};
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    /// 一份不可变配置+数据快照。Arc 共享，写时复制。
    ///
    /// `locale` 字段存**保留编码后缀**的规范 id（如 `zh_cn.UTF-8`），供 `get_locale`
    /// 原样带回；一切文件/表查找都经 [`normalize::match_key`] 剥离后缀后再比对。
    ///
    /// `cur_key` 是 `locale` 对应的匹配键缓存：使 `get_text(None)` 热路径免去每次
    /// `canonical`+`match_key` 的重复扫描与小写分配。所有会改 `locale` 的写入点
    /// 必须同步刷新 `cur_key`。
    #[derive(Clone, Debug)]
    pub struct Snapshot {
        pub locale: String,
        /// `locale` 的匹配键缓存（去后缀、小写）。与 `locale` 保持一致。
        pub cur_key: String,
        pub domain: String,
        pub locale_dirs: Vec<String>,
        pub fallback_order: Option<Vec<String>>,
        /// locale(匹配键) -> (key -> segs)。内存已加载数据（手动注入 + 按需缓存）。
        pub tables: HashMap<String, HashMap<String, Vec<Segment>>>,
        /// 已尝试从文件加载过的 (匹配键locale, domain)，避免重复 IO。
        pub loaded_files: HashSet<(String, String)>,
    }

    impl Snapshot {
        pub fn initial() -> Self {
            let dirs = default_locale_dirs();
            // 首次即尝试系统 locale（保留后缀）；取不到则退化为 "c"（C/POSIX 由调用方硬编码）。
            let locale = system::get_system_locale()
                .and_then(|s| normalize::canonical(&s).ok())
                .unwrap_or_else(|| "c".into());
            // 预计算匹配键缓存（locale 此时已是规范 id，match_key 不会失败）。
            let cur_key = normalize::match_key(&locale).unwrap_or_else(|_| "c".into());
            let fallback_order = env_fallback_order().or_else(|| {
                let sys = system::system_fallback_order();
                if sys.is_empty() { None } else { Some(sys) }
            });
            Snapshot {
                locale,
                cur_key,
                domain: "messages".into(),
                locale_dirs: dirs,
                fallback_order,
                tables: HashMap::new(),
                loaded_files: HashSet::new(),
            }
        }
    }

    /// 默认查找目录：用户级优先，系统级次之。可被 QX_LOCALE_DIR 覆盖（`:`或`;`分隔）。
    pub fn default_locale_dirs() -> Vec<String> {
        if let Ok(v) = std::env::var("QX_LOCALE_DIR") {
            let d: Vec<String> = v
                .split(|c| c == ':' || c == ';')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            if !d.is_empty() {
                return d;
            }
        }
        platform_default_dirs()
    }

    #[cfg(unix)]
    fn platform_default_dirs() -> Vec<String> {
        let mut dirs = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(format!("{home}/.local/share/qx-locale"));
        }
        dirs.push("/usr/share/qx-locale".into());
        dirs
    }

    #[cfg(windows)]
    fn platform_default_dirs() -> Vec<String> {
        // 用户级 AppData 优先，系统级 ProgramData 次之。
        let mut dirs = Vec::new();
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(format!("{local}\\qx-locale"));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            dirs.push(format!("{appdata}\\qx-locale"));
        }
        if let Ok(pd) = std::env::var("ProgramData") {
            dirs.push(format!("{pd}\\qx-locale"));
        }
        dirs
    }

    pub fn env_fallback_order() -> Option<Vec<String>> {
        std::env::var("QX_LOCALE_FALLBACK").ok().map(|v| {
            v.split(|c| c == ':' || c == ';')
                .filter(|s| !s.is_empty())
                .filter_map(|s| normalize::match_key(s).ok())
                .collect()
        })
    }

    /// 共享状态：全局 RwLock<Arc<Snapshot>>。
    pub struct Global { pub snap: RwLock<Arc<Snapshot>> }
    impl Global {
        pub fn new() -> Self { Global { snap: RwLock::new(Arc::new(Snapshot::initial())) } }
        /// 读：克隆 Arc（廉价、无锁热路径）。
        pub fn read(&self) -> Arc<Snapshot> { self.snap.read().unwrap().clone() }
        /// 写：make_mut 触发 COW，返回更新后的 Arc 克隆。
        pub fn update<R>(&self, f: impl FnOnce(&mut Snapshot) -> R) -> R {
            let mut g = self.snap.write().unwrap();
            let m = Arc::make_mut(&mut g);
            f(m)
        }
    }

    /// 尝试从文件按需加载某 (locale, domain) 到快照表。`locale` 为原始或匹配键皆可，
    /// 内部统一经 match_key 规范化后定位目录与去重。返回是否新加载。
    pub fn load_from_files(snap: &mut Snapshot, locale: &str, domain: &str) -> Result<bool> {
        let mkey = normalize::match_key(locale)?;
        // C/POSIX 不做翻译文件，直接跳过。
        if normalize::is_builtin_key(&mkey) {
            snap.loaded_files.insert((mkey.clone(), domain.to_string()));
            return Ok(false);
        }
        let key = (mkey.clone(), domain.to_string());
        if snap.loaded_files.contains(&key) {
            return Ok(false);
        }
        let mut loaded_any = false;
        let mut merged: HashMap<String, Vec<Segment>> = HashMap::new();
        for base in &snap.locale_dirs {
            let file = PathBuf::from(base).join(&mkey).join(format!("{domain}.locale"));
            if file.exists() {
                let bytes = std::fs::read(&file).map_err(|e| Error::Io(format!("{}: {e}", file.display())))?;
                let entries = codec::decode_entries(&bytes)?;
                for (k, v) in entries { merged.insert(k, v); }
                loaded_any = true;
            }
        }
        snap.loaded_files.insert(key);
        if !merged.is_empty() {
            snap.tables.entry(mkey).or_default().extend(merged);
        }
        Ok(loaded_any)
    }
}

// ===========================================================================
// 运行时核心：get_text / 回退 / 插值
// ===========================================================================

mod runtime {
    use super::normalize;
    use super::segment::{self, Segment};
    use super::snapshot::{self, Snapshot};
    use super::system;
    use super::{Error, Result, MAX_EXPAND_DEPTH};
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};

    /// 全局状态单例。
    fn global() -> &'static snapshot::Global {
        static G: OnceLock<snapshot::Global> = OnceLock::new();
        G.get_or_init(snapshot::Global::new)
    }

    thread_local! {
        static TLS: std::cell::RefCell<Option<Arc<Snapshot>>> = const { std::cell::RefCell::new(None) };
    }

    // ---------- 全局 API ----------

    /// 设置当前 locale。入参保留编码后缀（`-`→`_`、小写规范化主体，`.xxx` 原样保留）。
    pub fn set_locale(tag: &str) -> Result<()> {
        let n = normalize::canonical(tag)?;
        let ck = normalize::match_key(&n)?;
        global().update(|s| { s.locale = n; s.cur_key = ck; });
        Ok(())
    }
    /// 获取当前 locale（**保留编码后缀**，如 `zh_cn.UTF-8`）。
    pub fn get_locale() -> Result<String> { Ok(global().read().locale.clone()) }

    /// 获取系统 locale（屏蔽平台差异，**原样返回，不做别名映射**，可能是 C/POSIX）。
    pub fn get_system_locale() -> Option<String> { system::get_system_locale() }

    pub fn set_domain(d: &str) -> Result<()> {
        if d.is_empty() || d.contains('/') || d.contains('\\') {
            return Err(Error::InvalidDomain(d.to_string()));
        }
        global().update(|s| { s.domain = d.to_string(); });
        Ok(())
    }
    pub fn get_domain() -> Result<String> { Ok(global().read().domain.clone()) }

    pub fn set_locale_dir(dirs: &[String]) -> Result<()> {
        if dirs.is_empty() { return Err(Error::Other("locale_dirs empty".into())); }
        global().update(|s| { s.locale_dirs = dirs.to_vec(); s.loaded_files.clear(); });
        Ok(())
    }
    pub fn get_locale_dir() -> Result<Vec<String>> { Ok(global().read().locale_dirs.clone()) }

    pub fn set_fallback_order(order: &[String]) -> Result<Vec<String>> {
        let mut bad = Vec::new();
        let mut ok = Vec::new();
        for o in order {
            match normalize::match_key(o) {
                Ok(n) => ok.push(n),
                Err(_) => bad.push(o.clone()),
            }
        }
        global().update(|s| { s.fallback_order = Some(ok.clone()); });
        // 非法项：告知调用方，但不中断
        if bad.is_empty() { Ok(ok) } else { Err(Error::Other(format!("ignored invalid fallback entries: {}", bad.join(", ")))) }
    }
    pub fn get_fallback_order() -> Result<Option<Vec<String>>> { Ok(global().read().fallback_order.clone()) }

    pub fn load_locale_file(path: &str, locale: &str, domain: &str) -> Result<()> {
        let mkey = normalize::match_key(locale)?;
        let bytes = std::fs::read(path).map_err(|e| Error::Io(format!("{path}: {e}")))?;
        load_bytes_inner(&mkey, domain, &bytes, true)
    }
    pub fn load_locale_bin(bytes: &[u8], locale: &str, domain: &str) -> Result<()> {
        let mkey = normalize::match_key(locale)?;
        load_bytes_inner(&mkey, domain, bytes, true)
    }

    fn load_bytes_inner(mkey: &str, domain: &str, bytes: &[u8], to_global: bool) -> Result<()> {
        let entries = super::codec::decode_entries(bytes)?;
        let apply = |s: &mut Snapshot| {
            let t = s.tables.entry(mkey.to_string()).or_default();
            for (k, v) in entries { t.insert(k, v); }
            s.loaded_files.insert((mkey.to_string(), domain.to_string()));
        };
        if to_global { global().update(apply); }
        else {
            TLS.with(|c| {
                let mut b = c.borrow_mut();
                let snap = b.as_mut().ok_or(Error::ThreadNotEnabled)?;
                let m = Arc::make_mut(snap);
                apply(m);
                Ok::<(), Error>(())
            })?;
        }
        Ok(())
    }

    // ---------- 变量视图：单条 & 批量共用展开核心，零额外分配 ----------

    /// 变量查找视图。单条查询传 `Single(map)`；批量查询传 `Batch`。
    /// 这样展开核心只写一份，且批量路径无需为每条 key 合并出新的 HashMap。
    #[derive(Clone, Copy)]
    enum BorrowedVars<'a> {
        Single(&'a HashMap<String, String>),
        Batch {
            global: &'a HashMap<String, String>,
            per_key: &'a HashMap<String, HashMap<String, String>>,
            cur: &'a str,
        },
    }

    impl<'a> BorrowedVars<'a> {
        #[inline]
        fn lookup(&self, name: &str) -> Option<&'a str> {
            match self {
                BorrowedVars::Single(m) => m.get(name).map(|s| s.as_str()),
                BorrowedVars::Batch { global, per_key, cur } => {
                    // key 级优先，其次 global
                    if let Some(pk) = per_key.get(*cur) {
                        if let Some(v) = pk.get(name) {
                            return Some(v.as_str());
                        }
                    }
                    global.get(name).map(|s| s.as_str())
                }
            }
        }
    }

    // ---------- 查找上下文：避免每次 get_text 都克隆整个 Snapshot ----------

    /// 只读查找的中间结果：要么命中、要么需要触发一次按需加载、要么确定缺失/出错。
    enum LookupOutcome {
        /// 需要先加载 (locale, domain) 再重试。
        NeedLoad(String, String),
        /// 已确定整条链都找不到（或遇到非加载类错误）。
        NotFound(String),
        /// 其它错误（非法 locale/key 等）。
        Err(Error),
    }

    impl From<Error> for LookupOutcome {
        fn from(e: Error) -> Self { LookupOutcome::Err(e) }
    }

    impl From<LookupOutcome> for Error {
        fn from(o: LookupOutcome) -> Self {
            match o {
                LookupOutcome::NeedLoad(_, _) => Error::Internal("unresolved load request".into()),
                LookupOutcome::NotFound(s) => Error::KeyNotFound(s),
                LookupOutcome::Err(e) => e,
            }
        }
    }

    enum Lookup {
        Hit(Vec<Segment>),
        NeedLoad(String),
        Miss,
    }

    /// 只读查找：返回 Ok(Some(segs)) 命中，Ok(None) 未命中，Err(NeedLoad) 需要加载。
    /// `cur` 为**匹配键**（已去后缀、小写）。不再做 C 兜底文件加载（C/POSIX 由调用方硬编码）。
    fn resolve_segments_readonly(
        snap: &Snapshot,
        cur: &str,
        domain: &str,
        key: &str,
    ) -> std::result::Result<Option<Vec<Segment>>, LookupOutcome> {
        // 1) 当前 locale
        match lookup_locale_readonly(snap, cur, domain, key)? {
            Lookup::Hit(s) => return Ok(Some(s)),
            Lookup::NeedLoad(loc) => return Err(LookupOutcome::NeedLoad(loc, domain.to_string())),
            Lookup::Miss => {}
        }
        // 2) fallback 链（自定义顺序或默认层级回退）
        let chain = build_fallback_chain(cur, &snap.fallback_order);
        for loc in chain {
            match lookup_locale_readonly(snap, &loc, domain, key)? {
                Lookup::Hit(s) => return Ok(Some(s)),
                Lookup::NeedLoad(l) => return Err(LookupOutcome::NeedLoad(l, domain.to_string())),
                Lookup::Miss => {}
            }
        }
        // 3) 不再回退到 C 翻译文件（C/POSIX 由调用方按内置表自行硬编码）。
        Ok(None)
    }

    /// 在只读快照上查单个 locale：`locale` 为匹配键。内存命中 / 未加载过文件则请求加载 / 否则未命中。
    fn lookup_locale_readonly(
        snap: &Snapshot,
        locale: &str,
        domain: &str,
        key: &str,
    ) -> std::result::Result<Lookup, LookupOutcome> {
        // C/POSIX 不做翻译文件：直接未命中（交调用方硬编码）。
        if normalize::is_builtin_key(locale) {
            return Ok(Lookup::Miss);
        }
        if let Some(t) = snap.tables.get(locale) {
            if let Some(segs) = t.get(key) {
                return Ok(Lookup::Hit(segs.clone()));
            }
        }
        if !snap.loaded_files.contains(&(locale.to_string(), domain.to_string())) {
            return Ok(Lookup::NeedLoad(locale.to_string()));
        }
        Ok(Lookup::Miss)
    }

    /// 段列表是否可在给定变量表下零拷贝返回（全字面量 => 无变量/locale引用需展开）。
    /// 与变量表无关，纯结构判定。
    fn is_static_literal(segs: &[Segment]) -> bool {
        segment::is_all_literal(segs)
    }

    /// 把纯字面量段拼成单个 &str 的快路径：仅当**恰好一段** Literal 时可零拷贝借用。
    /// 多段字面量仍需拼接（返回 None 交给通用展开）。
    fn single_literal_text(segs: &[Segment]) -> Option<&str> {
        match segs {
            [Segment::Literal(t)] => Some(t.as_str()),
            _ => None,
        }
    }

    /// 只读展开段列表。纯字面量命中零拷贝（返回 Cow::Borrowed）；含变量/引用才拼接。
    /// 返回的 `Cow` 借用自 `segs`（纯字面量单段快路径），故生命周期与 `segs` 绑定。
    fn expand_segments_readonly<'a>(
        snap: &Snapshot,
        domain: &str,
        cur_locale: &str,
        segs: &'a [Segment],
        vars: BorrowedVars<'_>,
        stack: &mut Vec<String>,
        depth: &mut usize,
    ) -> std::result::Result<Cow<'a, str>, LookupOutcome> {
        // 快路径：绝大多数条目是纯字面量，且常为单段 => 零拷贝直接借用。
        if is_static_literal(segs) {
            if let Some(t) = single_literal_text(segs) {
                return Ok(Cow::Borrowed(t));
            }
            // 多段字面量：仍需拼接，但不能借用（无单一 &str），走下方通用拼接。
        }
        let mut out = String::new();
        for s in segs {
            match s {
                Segment::Literal(t) => out.push_str(t),
                Segment::Var(name) => {
                    let val = vars.lookup(name).ok_or_else(|| LookupOutcome::Err(Error::UndefinedVar(name.to_string())))?;
                    let sub_segs = segment::scan(val).map_err(LookupOutcome::Err)?;
                    *depth += 1;
                    if *depth > MAX_EXPAND_DEPTH {
                        return Err(LookupOutcome::Err(Error::ExpandCycle(format!("max expand depth exceeded at var {name}"))));
                    }
                    let expanded = expand_segments_readonly(snap, domain, cur_locale, &sub_segs, vars, stack, depth)?;
                    out.push_str(&expanded);
                    *depth -= 1;
                }
                Segment::LocaleRef(ref_key) => {
                    if stack.contains(ref_key) {
                        let mut c = stack.clone(); c.push(ref_key.clone());
                        return Err(LookupOutcome::Err(Error::ExpandCycle(c.join(" -> "))));
                    }
                    let resolved = match resolve_segments_readonly(snap, cur_locale, domain, ref_key)? {
                        Some(s) => s,
                        None => return Err(LookupOutcome::NotFound(format!("{domain}:{ref_key} (locale={cur_locale})"))),
                    };
                    stack.push(ref_key.clone());
                    *depth += 1;
                    if *depth > MAX_EXPAND_DEPTH {
                        return Err(LookupOutcome::Err(Error::ExpandCycle(format!("max expand depth exceeded at locale ref {ref_key}"))));
                    }
                    let expanded = expand_segments_readonly(snap, domain, cur_locale, &resolved, vars, stack, depth)?;
                    out.push_str(&expanded);
                    *depth -= 1;
                    stack.pop();
                }
            }
        }
        Ok(Cow::Owned(out))
    }

    /// 单次只读查找+展开（供 get_text 用）。返回 owned String。
    fn try_lookup_readonly(
        snap: &Snapshot,
        cur: &str,
        domain: &str,
        key: &str,
        vars: BorrowedVars<'_>,
    ) -> std::result::Result<String, LookupOutcome> {
        match resolve_segments_readonly(snap, cur, domain, key) {
            Ok(Some(segs)) => {
                let cow = expand_segments_readonly(snap, domain, cur, &segs, vars, &mut Vec::new(), &mut 0)?;
                Ok(cow.into_owned())
            }
            Ok(None) => Err(LookupOutcome::NotFound(format!("{domain}:{key} (locale={cur})"))),
            Err(o) => Err(o),
        }
    }

    /// 带“按需加载重试”的查找执行器：全局版与线程版共用，仅加载闭包不同。
    fn retry_lookup(
        mut arc: Arc<Snapshot>,
        cur_key: &str,
        domain: &str,
        key: &str,
        vars: BorrowedVars<'_>,
        mut on_load: impl FnMut(&str, &str) -> std::result::Result<Arc<Snapshot>, LookupOutcome>,
    ) -> Result<String> {
        for _ in 0..64 {
            match try_lookup_readonly(&arc, cur_key, domain, key, vars) {
                Ok(s) => return Ok(s),
                Err(LookupOutcome::NeedLoad(loc, dom)) => {
                    arc = on_load(&loc, &dom).map_err(Error::from)?;
                }
                Err(LookupOutcome::NotFound(s)) => return Err(Error::KeyNotFound(s)),
                Err(LookupOutcome::Err(e)) => return Err(e),
            }
        }
        Err(Error::Internal("too many on-demand loads".into()))
    }

    /// 解析当前 locale 的匹配键：显式 locale 走 canonical+match_key；缺省用快照缓存的 cur_key（零分配）。
    fn resolve_cur_key<'a>(arc: &'a Snapshot, locale: Option<&str>) -> Result<Cow<'a, str>> {
        Ok(match locale {
            Some(l) => Cow::Owned(normalize::match_key(&normalize::canonical(l)?)?),
            None => Cow::Borrowed(arc.cur_key.as_str()),
        })
    }

    /// 全局 get_text：基于 Arc 只读查找；只在需要按需加载时才获取写锁。
    pub fn get_text(key: &str, domain: Option<&str>, locale: Option<&str>, vars: &HashMap<String, String>) -> Result<String> {
        if key.is_empty() { return Err(Error::InvalidKey(key.to_string())); }
        let arc = global().read();
        let domain = domain.unwrap_or(&arc.domain).to_string();
        if domain.is_empty() { return Err(Error::InvalidDomain(domain)); }
        let cur_key = resolve_cur_key(&arc, locale)?.into_owned();

        retry_lookup(arc, &cur_key, &domain, key, BorrowedVars::Single(vars), |loc, dom| {
            let mut load_err = None;
            global().update(|s| {
                if let Err(e) = snapshot::load_from_files(s, loc, dom) {
                    load_err = Some(e);
                }
            });
            match load_err {
                None => Ok(global().read()),
                Some(e) => Err(LookupOutcome::Err(e)),
            }
        })
    }

    // ---------- 线程局部 API ----------

    pub fn thread_locale_enable() -> Result<()> {
        let g = global().read();
        TLS.with(|c| { *c.borrow_mut() = Some(g); });
        Ok(())
    }
    pub fn thread_locale_disable() {
        TLS.with(|c| { *c.borrow_mut() = None; });
    }

    pub fn thread_set_locale(tag: &str) -> Result<()> {
        let n = normalize::canonical(tag)?;
        let ck = normalize::match_key(&n)?;
        tls_update(|s| { s.locale = n; s.cur_key = ck; })
    }
    pub fn thread_get_locale() -> Result<String> {
        tls_read(|s| s.locale.clone())
    }
    pub fn thread_get_system_locale() -> Option<String> { system::get_system_locale() }
    pub fn thread_set_domain(d: &str) -> Result<()> {
        if d.is_empty() || d.contains('/') || d.contains('\\') { return Err(Error::InvalidDomain(d.to_string())); }
        tls_update(|s| { s.domain = d.to_string(); })
    }
    pub fn thread_get_domain() -> Result<String> { tls_read(|s| s.domain.clone()) }
    pub fn thread_set_locale_dir(dirs: &[String]) -> Result<()> {
        if dirs.is_empty() { return Err(Error::Other("locale_dirs empty".into())); }
        tls_update(|s| { s.locale_dirs = dirs.to_vec(); s.loaded_files.clear(); })
    }
    pub fn thread_get_locale_dir() -> Result<Vec<String>> { tls_read(|s| s.locale_dirs.clone()) }
    pub fn thread_set_fallback_order(order: &[String]) -> Result<Vec<String>> {
        let mut bad = Vec::new(); let mut ok = Vec::new();
        for o in order { match normalize::match_key(o) { Ok(n) => ok.push(n), Err(_) => bad.push(o.clone()) } }
        tls_update(|s| { s.fallback_order = Some(ok.clone()); })?;
        if bad.is_empty() { Ok(ok) } else { Err(Error::Other(format!("ignored invalid fallback entries: {}", bad.join(", ")))) }
    }
    pub fn thread_get_fallback_order() -> Result<Option<Vec<String>>> { tls_read(|s| s.fallback_order.clone()) }
    pub fn thread_load_locale_file(path: &str, locale: &str, domain: &str) -> Result<()> {
        let mkey = normalize::match_key(locale)?;
        let bytes = std::fs::read(path).map_err(|e| Error::Io(format!("{path}: {e}")))?;
        load_bytes_inner(&mkey, domain, &bytes, false)
    }
    pub fn thread_load_locale_bin(bytes: &[u8], locale: &str, domain: &str) -> Result<()> {
        let mkey = normalize::match_key(locale)?;
        load_bytes_inner(&mkey, domain, bytes, false)
    }

    /// 线程局部 get_text。
    pub fn thread_get_text(key: &str, domain: Option<&str>, locale: Option<&str>, vars: &HashMap<String, String>) -> Result<String> {
        if key.is_empty() { return Err(Error::InvalidKey(key.to_string())); }

        let arc0: Arc<Snapshot> = TLS.with(|c| {
            let b = c.borrow();
            b.as_ref().cloned().ok_or(Error::ThreadNotEnabled)
        })?;

        let domain = domain.unwrap_or(&arc0.domain).to_string();
        if domain.is_empty() { return Err(Error::InvalidDomain(domain)); }
        let cur_key = resolve_cur_key(&arc0, locale)?.into_owned();

        retry_lookup(arc0, &cur_key, &domain, key, BorrowedVars::Single(vars), |loc, dom| {
            TLS.with(|c| -> std::result::Result<Arc<Snapshot>, LookupOutcome> {
                let mut b = c.borrow_mut();
                let snap = b.as_mut().ok_or(LookupOutcome::Err(Error::ThreadNotEnabled))?;
                let m = Arc::make_mut(snap);
                if let Err(e) = snapshot::load_from_files(m, loc, dom) {
                    return Err(LookupOutcome::Err(e));
                }
                Ok(snap.clone())
            })
        })
    }

    fn tls_read<R>(f: impl FnOnce(&Snapshot) -> R) -> Result<R> {
        TLS.with(|c| {
            let b = c.borrow();
            let snap = b.as_ref().ok_or(Error::ThreadNotEnabled)?;
            Ok(f(snap))
        })
    }
    fn tls_update(f: impl FnOnce(&mut Snapshot)) -> Result<()> {
        TLS.with(|c| {
            let mut b = c.borrow_mut();
            let snap = b.as_mut().ok_or(Error::ThreadNotEnabled)?;
            let m = Arc::make_mut(snap);
            f(m);
            Ok(())
        })
    }

    // ---------- 批量查询核心 ----------

    /// 判断某 key 的查找错误是否属于“局部错误”（仅该 key 失败，其余照常返回）。
    /// 局部错误：key 缺失、展开环、未定义变量等与单个 key 内容相关的失败。
    /// 非局部（全局性）错误：domain/locale 非法、线程视图未启用、IO/格式损坏等，
    /// 这些会影响整批，应让整批返回 Err。
    fn is_per_key_error(e: &Error) -> bool {
        matches!(e,
            Error::KeyNotFound(_)
            | Error::ExpandCycle(_)
            | Error::RefCycle(_)
            | Error::UndefinedVar(_)
        )
    }

    /// 批量执行：对 order 中每个 key 复用单条查找核心（含按需加载重试）。
    /// `thread_local_mode=true` 走线程局部视图（需已 enable）。
    ///
    /// **部分成功语义**：单个 key 查找失败（NotFound / 展开环 / 未定义变量等局部错误）
    /// 不中断整批——成功的进 `map`，失败的进 `errors`（key -> 错误描述），
    /// `order` 始终保留全部 key。仅当遇到全局性错误（domain/locale 非法、
    /// 线程视图未启用等）时整批返回 Err。
    pub(crate) fn batch_exec_inner(
        order: Vec<String>,
        domain: Option<&str>,
        locale: Option<&str>,
        global_vars: &HashMap<String, String>,
        per_key: &HashMap<String, HashMap<String, String>>,
        thread_local_mode: bool,
    ) -> Result<crate::batch::BatchResult> {
        if order.is_empty() {
            return Err(Error::InvalidKey("batch keys empty".into()));
        }
        let mut out_map = HashMap::with_capacity(order.len());
        let mut errors: HashMap<String, String> = HashMap::new();

        // 取快照 + domain/cur_key（全局性错误在此处直接 ? 返回 Err）。
        // 用一个闭包封装“单 key 查找”，两处模式（全局/线程局部）仅加载回调不同。
        if thread_local_mode {
            let arc0: Arc<Snapshot> = TLS.with(|c| {
                let b = c.borrow();
                b.as_ref().cloned().ok_or(Error::ThreadNotEnabled)
            })?;
            let domain = domain.unwrap_or(&arc0.domain).to_string();
            if domain.is_empty() { return Err(Error::InvalidDomain(domain)); }
            let cur_key = resolve_cur_key(&arc0, locale)?.into_owned();
            for k in &order {
                let vars = BorrowedVars::Batch { global: global_vars, per_key, cur: k.as_str() };
                match retry_lookup(arc0.clone(), &cur_key, &domain, k, vars, |loc, dom| {
                    TLS.with(|c| -> std::result::Result<Arc<Snapshot>, LookupOutcome> {
                        let mut b = c.borrow_mut();
                        let snap = b.as_mut().ok_or(LookupOutcome::Err(Error::ThreadNotEnabled))?;
                        let m = Arc::make_mut(snap);
                        if let Err(e) = snapshot::load_from_files(m, loc, dom) {
                            return Err(LookupOutcome::Err(e));
                        }
                        Ok(snap.clone())
                    })
                }) {
                    Ok(s) => { out_map.insert(k.clone(), s); }
                    Err(e) if is_per_key_error(&e) => { errors.insert(k.clone(), e.to_string()); }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let arc = global().read();
            let domain = domain.unwrap_or(&arc.domain).to_string();
            if domain.is_empty() { return Err(Error::InvalidDomain(domain)); }
            let cur_key = resolve_cur_key(&arc, locale)?.into_owned();
            for k in &order {
                let vars = BorrowedVars::Batch { global: global_vars, per_key, cur: k.as_str() };
                match retry_lookup(arc.clone(), &cur_key, &domain, k, vars, |loc, dom| {
                    let mut load_err = None;
                    global().update(|s| {
                        if let Err(e) = snapshot::load_from_files(s, loc, dom) {
                            load_err = Some(e);
                        }
                    });
                    match load_err {
                        None => Ok(global().read()),
                        Some(e) => Err(LookupOutcome::Err(e)),
                    }
                }) {
                    Ok(s) => { out_map.insert(k.clone(), s); }
                    Err(e) if is_per_key_error(&e) => { errors.insert(k.clone(), e.to_string()); }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(crate::batch::BatchResult { map: out_map, order, errors })
    }

    /// 构造 fallback 链（不含 C 兜底，C/POSIX 交调用方硬编码）。
    fn build_fallback_chain(cur: &str, order: &Option<Vec<String>>) -> Vec<String> {
        if let Some(o) = order {
            // 自定义顺序：纯按数组，不叠加层级回退
            return o.iter().filter(|x| x.as_str() != cur).cloned().collect();
        }
        // 默认层级回退：去 _ 后缀逐级，如 en_US -> en
        let mut chain = Vec::new();
        let mut s = cur.to_string();
        while let Some(idx) = s.rfind('_') {
            s = s[..idx].to_string();
            if !s.is_empty() { chain.push(s.clone()); }
        }
        chain
    }
}

// ===========================================================================
// 批量查询：get_batch_text / thread_get_batch_text
// ===========================================================================

pub mod batch {
    use super::{Error, Result};
    use std::collections::HashMap;

    /// 批量查询变量表。
    /// - `global`：本批所有 key 通用的变量。
    /// - `per_key`：按 key 覆盖；某 key 与 global 同名时，**key 级优先**。
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct BatchVars {
        pub global: HashMap<String, String>,
        pub per_key: HashMap<String, HashMap<String, String>>,
    }

    impl BatchVars {
        pub fn new() -> Self { Self::default() }
        /// 只给全局变量（最常见的“整批通用变量”场景）。
        pub fn with_global(global: HashMap<String, String>) -> Self {
            Self { global, per_key: HashMap::new() }
        }
    }

    /// 批量查询结果（**部分成功语义**）：
    /// - `map`：查找**成功**的 key -> 文本（关联数组）。
    /// - `order`：key 的查询顺序（与入参 `keys` 一致、去重后保留首次出现序），便于确定性遍历。
    /// - `errors`：查找**失败**的 key -> 错误描述（局部错误，如 key 缺失 / 展开环 / 未定义变量）。
    ///
    /// 不变量：`map` 与 `errors` 的 key 互不相交；二者键之并 == `order` 的集合。
    /// 即每个查询 key 要么在 `map`（成功）、要么在 `errors`（失败），不会遗漏。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BatchResult {
        pub map: HashMap<String, String>,
        pub order: Vec<String>,
        pub errors: HashMap<String, String>,
    }

    impl BatchResult {
        /// 按查询顺序返回**成功**的 (key, text) 序列。
        pub fn iter_ordered(&self) -> impl Iterator<Item = (&str, &str)> {
            self.order.iter().filter_map(|k| self.map.get(k).map(|v| (k.as_str(), v.as_str())))
        }

        /// 按查询顺序返回**失败**的 (key, error) 序列。
        pub fn iter_errors_ordered(&self) -> impl Iterator<Item = (&str, &str)> {
            self.order.iter().filter_map(|k| self.errors.get(k).map(|v| (k.as_str(), v.as_str())))
        }

        /// 是否全部成功（无失败 key）。
        pub fn is_full_success(&self) -> bool { self.errors.is_empty() }

        /// 是否全部失败（无成功 key）。
        pub fn is_full_failure(&self) -> bool { self.map.is_empty() && !self.order.is_empty() }

        /// 取某 key 的文本；若该 key 失败则返回 `Err(Error::KeyNotFound(msg))`。
        pub fn get(&self, key: &str) -> Result<&str> {
            if let Some(v) = self.map.get(key) { return Ok(v.as_str()); }
            if let Some(e) = self.errors.get(key) {
                return Err(Error::KeyNotFound(e.clone()));
            }
            Err(Error::KeyNotFound(format!("key not in batch result: {key}")))
        }
    }

    /// 入参 key 去重（保留首次出现序），并对每个 key 做非空校验。
    fn prepare_keys(keys: &[&str]) -> Result<Vec<String>> {
        let mut order = Vec::with_capacity(keys.len());
        let mut seen = std::collections::HashSet::new();
        for k in keys {
            if k.is_empty() { return Err(Error::InvalidKey((*k).to_string())); }
            if seen.insert(k.to_string()) {
                order.push(k.to_string());
            }
        }
        Ok(order)
    }

    /// 全局批量查询。**部分成功语义**：单个 key 缺失/失败只记入 `BatchResult::errors`，
    /// 其余 key 正常返回；仅全局性错误（domain 非法等）才返回 Err。
    pub fn get_batch_text(
        keys: &[&str],
        domain: Option<&str>,
        locale: Option<&str>,
        vars: &BatchVars,
    ) -> Result<BatchResult> {
        let order = prepare_keys(keys)?;
        super::__batch_exec(order, domain, locale, &vars.global, &vars.per_key, false)
    }

    /// 线程局部批量查询。需先 `thread_locale_enable()`。
    pub fn thread_get_batch_text(
        keys: &[&str],
        domain: Option<&str>,
        locale: Option<&str>,
        vars: &BatchVars,
    ) -> Result<BatchResult> {
        let order = prepare_keys(keys)?;
        super::__batch_exec(order, domain, locale, &vars.global, &vars.per_key, true)
    }
}

/// 批量底层执行：复用 runtime 的查找核心。crate 根可见，供 batch 模块与 ffi 调用，
/// 避免 batch <-> runtime 的可见性纠缠。
#[doc(hidden)]
pub fn __batch_exec(
    order: Vec<String>,
    domain: Option<&str>,
    locale: Option<&str>,
    global: &std::collections::HashMap<String, String>,
    per_key: &std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    thread_local: bool,
) -> Result<batch::BatchResult> {
    runtime::batch_exec_inner(order, domain, locale, global, per_key, thread_local)
}

// ===========================================================================
// 对外 Rust 原生 API（rlib 消费方直接用）
// ===========================================================================

pub use runtime::{
    get_domain, get_fallback_order, get_locale, get_locale_dir, get_system_locale, get_text,
    load_locale_bin, load_locale_file, set_domain, set_fallback_order, set_locale,
    set_locale_dir, thread_get_domain, thread_get_fallback_order, thread_get_locale,
    thread_get_locale_dir, thread_get_system_locale, thread_get_text, thread_load_locale_bin,
    thread_load_locale_file, thread_locale_disable, thread_locale_enable,
    thread_set_domain, thread_set_fallback_order, thread_set_locale,
    thread_set_locale_dir,
};

pub use batch::{get_batch_text, thread_get_batch_text, BatchResult, BatchVars};
pub use encode::{encode_locale, render_builtin_rs, EncodeResult, LocaleBlob};
pub use decode::{decode_locale, decode_locale_file, infer_locale_domain, Mode as DecodeMode};
pub use normalize::{canonical as canonical_locale, match_key as locale_match_key};

// ===========================================================================
// C FFI（cdylib 导出层）：extern "C" 薄壳，仅导出 qx_* 符号
// ===========================================================================

pub mod ffi {
    use super::runtime;
    use super::{Error, Result};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};

    thread_local! {
        static LAST_ERR: RefCell<Option<String>> = const { RefCell::new(None) };
        /// 记录本线程 str_list 分配时 boxed slice 的元素个数（含结尾 NULL）。
        /// 使 qx_free_str_list 能按原长度重建 Box，避免依赖 NULL 扫描推算长度。
        static LIST_CAP: RefCell<Option<usize>> = const { RefCell::new(None) };
    }

    fn list_new(ptrs: Vec<*mut c_char>) -> *mut *mut c_char {
        let n = ptrs.len();
        let raw = Box::into_raw(ptrs.into_boxed_slice()) as *mut *mut c_char;
        LIST_CAP.with(|c| *c.borrow_mut() = Some(n));
        raw
    }

    fn set_err(e: &Error) {
        LAST_ERR.with(|c| *c.borrow_mut() = Some(e.to_string()));
    }
    fn clear_err() { LAST_ERR.with(|c| *c.borrow_mut() = None); }

    /// 把 Rust String 转成 C 堆串（调用方须用 qx_free_str 释放）。
    unsafe fn to_c(s: String) -> *mut c_char {
        match CString::new(s) {
            Ok(cs) => cs.into_raw(),
            Err(_) => std::ptr::null_mut(),
        }
    }

    unsafe fn ptr_to_str<'a>(p: *const c_char) -> Result<&'a str> {
        if p.is_null() { return Err(Error::Other("null string pointer".into())); }
        CStr::from_ptr(p).to_str().map_err(|e| Error::Other(format!("utf-8: {e}")))
    }

    #[no_mangle]
    pub extern "C" fn qx_version() -> *mut c_char {
        unsafe { to_c(env!("CARGO_PKG_VERSION").to_string()) }
    }

    #[no_mangle]
    pub extern "C" fn qx_set_locale(tag: *const c_char) -> c_int {
        clear_err();
        match unsafe { ptr_to_str(tag) }.and_then(|s| runtime::set_locale(s)) {
            Ok(_) => 0,
            Err(e) => { set_err(&e); -1 }
        }
    }
    #[no_mangle]
    pub extern "C" fn qx_get_locale() -> *mut c_char {
        clear_err();
        match runtime::get_locale() {
            Ok(s) => unsafe { to_c(s) },
            Err(e) => { set_err(&e); std::ptr::null_mut() }
        }
    }

    /// 获取系统 locale（原样返回，可能是 C/POSIX）。返回串须 qx_free_str 释放。
    #[no_mangle]
    pub extern "C" fn qx_get_system_locale() -> *mut c_char {
        clear_err();
        match runtime::get_system_locale() {
            Some(s) => unsafe { to_c(s) },
            None => std::ptr::null_mut(),
        }
    }
    #[no_mangle]
    pub extern "C" fn qx_set_domain(d: *const c_char) -> c_int {
        clear_err();
        match unsafe { ptr_to_str(d) }.and_then(|s| runtime::set_domain(s)) {
            Ok(_) => 0, Err(e) => { set_err(&e); -1 }
        }
    }
    #[no_mangle]
    pub extern "C" fn qx_get_domain() -> *mut c_char {
        clear_err();
        match runtime::get_domain() {
            Ok(s) => unsafe { to_c(s) }, Err(e) => { set_err(&e); std::ptr::null_mut() }
        }
    }

    /// dirs: NULL 结尾的字符串数组。
    #[no_mangle]
    pub extern "C" fn qx_set_locale_dir(dirs: *const *const c_char) -> c_int {
        clear_err();
        let run = || -> Result<()> {
            if dirs.is_null() { return Err(Error::Other("null dirs".into())); }
            let mut v = Vec::new();
            let mut i = 0;
            loop {
                let p = unsafe { *dirs.add(i) };
                if p.is_null() { break; }
                v.push(unsafe { ptr_to_str(p) }?.to_string());
                i += 1;
            }
            runtime::set_locale_dir(&v)
        };
        match run() { Ok(_) => 0, Err(e) => { set_err(&e); -1 } }
    }

    /// 返回 NULL 结尾字符串数组；用 qx_free_str_list 释放。
    #[no_mangle]
    pub extern "C" fn qx_get_locale_dir() -> *mut *mut c_char {
        clear_err();
        match runtime::get_locale_dir() {
            Ok(v) => str_list_to_c(v),
            Err(e) => { set_err(&e); std::ptr::null_mut() }
        }
    }

    #[no_mangle]
    pub extern "C" fn qx_set_fallback_order(order: *const *const c_char) -> c_int {
        clear_err();
        let run = || -> Result<()> {
            if order.is_null() { return Err(Error::Other("null order".into())); }
            let mut v = Vec::new();
            let mut i = 0;
            loop {
                let p = unsafe { *order.add(i) };
                if p.is_null() { break; }
                v.push(unsafe { ptr_to_str(p) }?.to_string());
                i += 1;
            }
            match runtime::set_fallback_order(&v) {
                Ok(_) => Ok(()),
                Err(Error::Other(_)) => Ok(()), // 非法项已忽略，不中断
                Err(e) => Err(e),
            }
        };
        match run() { Ok(_) => 0, Err(e) => { set_err(&e); -1 } }
    }

    #[no_mangle]
    pub extern "C" fn qx_load_locale_file(path: *const c_char, locale: *const c_char, domain: *const c_char) -> c_int {
        clear_err();
        let run = || -> Result<()> {
            let p = unsafe { ptr_to_str(path) }?;
            let l = unsafe { ptr_to_str(locale) }?;
            let d = unsafe { ptr_to_str(domain) }?;
            runtime::load_locale_file(p, l, d)
        };
        match run() { Ok(_) => 0, Err(e) => { set_err(&e); -1 } }
    }

    #[no_mangle]
    pub extern "C" fn qx_load_locale_bin(bytes: *const u8, len: usize, locale: *const c_char, domain: *const c_char) -> c_int {
        clear_err();
        let run = || -> Result<()> {
            if bytes.is_null() { return Err(Error::Other("null bytes".into())); }
            let b = unsafe { std::slice::from_raw_parts(bytes, len) };
            let l = unsafe { ptr_to_str(locale) }?;
            let d = unsafe { ptr_to_str(domain) }?;
            runtime::load_locale_bin(b, l, d)
        };
        match run() { Ok(_) => 0, Err(e) => { set_err(&e); -1 } }
    }

    /// vars: 双数组 keys/values，长度 len。可为 NULL（无变量）。
    #[no_mangle]
    pub extern "C" fn qx_get_text(
        key: *const c_char,
        domain: *const c_char,
        locale: *const c_char,
        keys: *const *const c_char,
        values: *const *const c_char,
        len: usize,
    ) -> *mut c_char {
        clear_err();
        let run = || -> Result<String> {
            let k = unsafe { ptr_to_str(key) }?.to_string();
            let d = if domain.is_null() { None } else { Some(unsafe { ptr_to_str(domain) }?.to_string()) };
            let l = if locale.is_null() { None } else { Some(unsafe { ptr_to_str(locale) }?.to_string()) };
            let vars = collect_vars(keys, values, len)?;
            runtime::get_text(&k, d.as_deref(), l.as_deref(), &vars)
        };
        match run() { Ok(s) => unsafe { to_c(s) }, Err(e) => { set_err(&e); std::ptr::null_mut() } }
    }

    #[no_mangle]
    pub extern "C" fn qx_free_str(p: *mut c_char) {
        if !p.is_null() { unsafe { drop(CString::from_raw(p)); } }
    }

    #[no_mangle]
    pub extern "C" fn qx_free_str_list(p: *mut *mut c_char) {
        if p.is_null() { return; }
        // 优先用分配时记录的长度；取不到则退化为 NULL 扫描（兼容旧行为）
        let cap = LIST_CAP.with(|c| c.borrow_mut().take());
        unsafe {
            let mut i = 0;
            let scanned = loop {
                let cur = *p.add(i);
                if cur.is_null() { break i; }
                drop(CString::from_raw(cur));
                i += 1;
            };
            let n = match cap {
                Some(c) if c >= scanned + 1 => c,
                _ => scanned + 1,
            };
            let _ = Box::from_raw(std::slice::from_raw_parts_mut(p, n) as *mut [*mut c_char]);
        }
    }

    #[no_mangle]
    pub extern "C" fn qx_last_error() -> *mut c_char {
        let msg = LAST_ERR.with(|c| c.borrow().clone()).unwrap_or_default();
        unsafe { to_c(msg) }
    }

    // ---- 线程局部 FFI ----
    #[no_mangle]
    pub extern "C" fn qx_thread_locale_enable() -> c_int {
        clear_err();
        match runtime::thread_locale_enable() { Ok(_) => 0, Err(e) => { set_err(&e); -1 } }
    }
    #[no_mangle]
    pub extern "C" fn qx_thread_locale_disable() { runtime::thread_locale_disable(); }

    #[no_mangle]
    pub extern "C" fn qx_thread_get_system_locale() -> *mut c_char {
        clear_err();
        match runtime::thread_get_system_locale() {
            Some(s) => unsafe { to_c(s) },
            None => std::ptr::null_mut(),
        }
    }

    #[no_mangle]
    pub extern "C" fn qx_thread_get_text(
        key: *const c_char, domain: *const c_char, locale: *const c_char,
        keys: *const *const c_char, values: *const *const c_char, len: usize,
    ) -> *mut c_char {
        clear_err();
        let run = || -> Result<String> {
            let k = unsafe { ptr_to_str(key) }?.to_string();
            let d = if domain.is_null() { None } else { Some(unsafe { ptr_to_str(domain) }?.to_string()) };
            let l = if locale.is_null() { None } else { Some(unsafe { ptr_to_str(locale) }?.to_string()) };
            let vars = collect_vars(keys, values, len)?;
            runtime::thread_get_text(&k, d.as_deref(), l.as_deref(), &vars)
        };
        match run() { Ok(s) => unsafe { to_c(s) }, Err(e) => { set_err(&e); std::ptr::null_mut() } }
    }

    // ===================== 批量查询 FFI =====================

    /// 单个 key 的变量段（C 侧扁平描述 per-key 覆盖）。
    #[repr(C)]
    pub struct QxKeyVars {
        /// 目标 key（与 qx_get_batch_text 的 keys 中的某项精确匹配）。
        pub key: *const c_char,
        /// 该 key 的变量名数组（NULL 结尾）。
        pub keys: *const *const c_char,
        /// 该 key 的变量值数组（与 keys 平行，长度 count）。
        pub values: *const *const c_char,
        /// 长度。
        pub count: usize,
    }

    /// 批量变量表（C 侧）。
    #[repr(C)]
    pub struct QxBatchVars {
        /// 全局通用变量（本批所有 key 通用）。可为 NULL（无全局变量）。
        pub global_keys: *const *const c_char,
        pub global_values: *const *const c_char,
        pub global_count: usize,
        /// per-key 覆盖表。可为 NULL（无覆盖）。key 级同名优先于 global。
        pub per_key: *const QxKeyVars,
        pub per_key_count: usize,
    }

    /// 批量查询。
    /// - keys：NULL 结尾的 key 数组（查询顺序即返回顺序）。
    /// - 返回：与 keys **同序、同长**的结果串数组（NULL 结尾）。某槽位为 NULL 表示该 key
    ///   缺失/无翻译（整批其它成功时）。整批失败返回 NULL（用 qx_last_error 取错）。
    /// - 释放：qx_free_str_list。
    #[no_mangle]
    pub extern "C" fn qx_get_batch_text(
        keys: *const *const c_char,
        domain: *const c_char,
        locale: *const c_char,
        vars: *const QxBatchVars,
    ) -> *mut *mut c_char {
        clear_err();
        let run = || -> Result<Vec<Option<String>>> {
            let key_list = collect_str_list(keys)?;
            let d = if domain.is_null() { None } else { Some(unsafe { ptr_to_str(domain) }?.to_string()) };
            let l = if locale.is_null() { None } else { Some(unsafe { ptr_to_str(locale) }?.to_string()) };
            let (global, per_key) = if vars.is_null() {
                (HashMap::new(), HashMap::new())
            } else {
                let v = unsafe { &*vars };
                let g = collect_vars(v.global_keys, v.global_values, v.global_count)?;
                let mut pk: HashMap<String, HashMap<String, String>> = HashMap::new();
                if !v.per_key.is_null() {
                    for i in 0..v.per_key_count {
                        let e = unsafe { &*v.per_key.add(i) };
                        let kn = unsafe { ptr_to_str(e.key) }?.to_string();
                        let m = collect_vars(e.keys, e.values, e.count)?;
                        pk.insert(kn, m);
                    }
                }
                (g, pk)
            };
            let res = super::__batch_exec(key_list, d.as_deref(), l.as_deref(), &global, &per_key, false)?;
            // 按查询顺序产出 Vec<Option<String>>
            Ok(res.order.iter().map(|k| res.map.get(k).cloned()).collect())
        };
        match run() {
            Ok(v) => opt_str_list_to_c(v),
            Err(e) => { set_err(&e); std::ptr::null_mut() }
        }
    }

    /// 线程局部批量查询（需先 qx_thread_locale_enable）。返回/释放同 qx_get_batch_text。
    #[no_mangle]
    pub extern "C" fn qx_thread_get_batch_text(
        keys: *const *const c_char,
        domain: *const c_char,
        locale: *const c_char,
        vars: *const QxBatchVars,
    ) -> *mut *mut c_char {
        clear_err();
        let run = || -> Result<Vec<Option<String>>> {
            let key_list = collect_str_list(keys)?;
            let d = if domain.is_null() { None } else { Some(unsafe { ptr_to_str(domain) }?.to_string()) };
            let l = if locale.is_null() { None } else { Some(unsafe { ptr_to_str(locale) }?.to_string()) };
            let (global, per_key) = if vars.is_null() {
                (HashMap::new(), HashMap::new())
            } else {
                let v = unsafe { &*vars };
                let g = collect_vars(v.global_keys, v.global_values, v.global_count)?;
                let mut pk: HashMap<String, HashMap<String, String>> = HashMap::new();
                if !v.per_key.is_null() {
                    for i in 0..v.per_key_count {
                        let e = unsafe { &*v.per_key.add(i) };
                        let kn = unsafe { ptr_to_str(e.key) }?.to_string();
                        let m = collect_vars(e.keys, e.values, e.count)?;
                        pk.insert(kn, m);
                    }
                }
                (g, pk)
            };
            let res = super::__batch_exec(key_list, d.as_deref(), l.as_deref(), &global, &per_key, true)?;
            Ok(res.order.iter().map(|k| res.map.get(k).cloned()).collect())
        };
        match run() {
            Ok(v) => opt_str_list_to_c(v),
            Err(e) => { set_err(&e); std::ptr::null_mut() }
        }
    }

    fn collect_vars(keys: *const *const c_char, values: *const *const c_char, len: usize) -> Result<HashMap<String, String>> {
        let mut vars = HashMap::new();
        if !keys.is_null() && !values.is_null() {
            for i in 0..len {
                let kp = unsafe { *keys.add(i) };
                if kp.is_null() { continue; }
                let ks = unsafe { ptr_to_str(kp) }?.to_string();
                let vs = if values.is_null() { String::new() } else {
                    let vp = unsafe { *values.add(i) };
                    if vp.is_null() { String::new() } else { unsafe { ptr_to_str(vp) }?.to_string() }
                };
                vars.insert(ks, vs);
            }
        }
        Ok(vars)
    }

    fn collect_str_list(list: *const *const c_char) -> Result<Vec<String>> {
        if list.is_null() { return Err(Error::Other("null key list".into())); }
        let mut v = Vec::new();
        let mut i = 0;
        loop {
            let p = unsafe { *list.add(i) };
            if p.is_null() { break; }
            v.push(unsafe { ptr_to_str(p) }?.to_string());
            i += 1;
        }
        Ok(v)
    }

    /// 生成 NULL 结尾串数组；None 槽位写 NULL（表示该项缺失/无翻译）。
    fn opt_str_list_to_c(v: Vec<Option<String>>) -> *mut *mut c_char {
        let mut ptrs: Vec<*mut c_char> = Vec::with_capacity(v.len() + 1);
        for opt in v {
            match opt {
                Some(s) => match CString::new(s) {
                    Ok(cs) => ptrs.push(cs.into_raw()),
                    Err(_) => {
                        for p in &ptrs { if !p.is_null() { unsafe { drop(CString::from_raw(*p)); } } }
                        return std::ptr::null_mut();
                    }
                },
                None => ptrs.push(std::ptr::null_mut()),
            }
        }
        ptrs.push(std::ptr::null_mut());
        list_new(ptrs)
    }

    fn str_list_to_c(v: Vec<String>) -> *mut *mut c_char {
        let mut ptrs: Vec<*mut c_char> = Vec::with_capacity(v.len() + 1);
        for s in v {
            match CString::new(s) {
                Ok(cs) => ptrs.push(cs.into_raw()),
                Err(_) => {
                    for p in &ptrs { unsafe { drop(CString::from_raw(*p)); } }
                    return std::ptr::null_mut();
                }
            }
        }
        ptrs.push(std::ptr::null_mut());
        list_new(ptrs)
    }
}
