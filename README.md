# qx-locale

一套轻量本地化（i18n）库，提供 Rust 原生（`rlib`）与 C / FFI（`cdylib`）两种形态。

- 源文件：TOML
- 二进制格式：MessagePack（`.locale`）
- 运行时能力：取文本、回退、别名、变量插值、locale 引用

---

## 特性

- **绝不 panic**：所有失败通过 `Result` / 返回码告知
- **一律 UTF-8**
- **locale 与文件名解耦**：section 名才是真正的 locale
- **回退链**：当前 locale → 别名 → 自定义顺序 / 逐级回退 → `c` 兜底
- **变量插值**：`${var:name}`
- **locale 引用**：`${locale:key}`（递归展开，防环）
- **别名**：`[alias]` 在编码期展开为实体文件
- **线程局部视图**：可选地为每个线程绑定独立的 locale/domain 配置

---

## 安装

```toml
[dependencies]
qx-locale = "0.1"
```

C / FFI 使用方直接链接产出的 `cdylib` 即可。

---

## 快速上手（Rust）

### 1. 准备 TOML 源文件

```toml
# messages.toml
[locale.en]
greeting = "Hello, ${var:name}!"
bye = "Goodbye"

[locale.zh]
greeting = "你好，${var:name}！"
bye = "再见"

[locale.c]
greeting = "Hello"
bye = "Bye"

[alias]
zh_cn = "zh"
```

### 2. 构建期：把 TOML 编码为 `.locale`

```rust
use qx_locale::encode_locale_file;

fn main() -> qx_locale::Result<()> {
    // 输出到 ./locales/<locale>/<domain>.locale
    let written = encode_locale_file(&["messages.toml"], "./locales", "messages")?;
    for p in written {
        println!("written: {p}");
    }
    Ok(())
}
```

### 3. 运行期：取文本

```rust
use std::collections::HashMap;
use qx_locale::{set_locale, set_locale_dir, set_domain, get_text};

fn main() -> qx_locale::Result<()> {
    set_locale_dir(&["./locales".into()])?;
    set_domain("messages")?;
    set_locale("zh-CN")?;          // 自动规范化为 zh_cn

    let mut vars = HashMap::new();
    vars.insert("name".into(), "Alice".into());

    let s = get_text("greeting", None, None, &vars)?;
    println!("{s}");               // 你好，Alice！
    Ok(())
}
```

---

## 运行时 API（Rust）

### 全局配置

| 函数 | 说明 |
| --- | --- |
| `set_locale(tag) -> Result<()>` | 设置当前 locale（宽松规范化：`-`/`_` 等价、大小写不敏感、忽略编码后缀） |
| `get_locale() -> Result<String>` | 读取当前 locale |
| `set_domain(domain) -> Result<()>` | 设置默认 domain |
| `get_domain() -> Result<String>` | 读取默认 domain |
| `set_locale_dir(&[String]) -> Result<()>` | 设置查找目录列表（清空已加载缓存） |
| `get_locale_dir() -> Result<Vec<String>>` | 读取查找目录 |
| `set_fallback_order(&[String]) -> Result<Vec<String>>` | 设置自定义回退顺序（返回实际生效列表；非法项被忽略并报错） |
| `get_fallback_order() -> Result<Option<Vec<String>>>` | 读取回退顺序 |

### 加载数据

| 函数 | 说明 |
| --- | --- |
| `load_locale_file(path, locale, domain) -> Result<()>` | 从 `.locale` 文件加载 |
| `load_locale_bin(&[u8], locale, domain) -> Result<()>` | 从内存字节加载 |

### 取文本

```rust
get_text(key, domain, locale, vars) -> Result<String>
```

- `key`：要取的消息键
- `domain`：`None` 使用当前默认 domain
- `locale`：`None` 使用当前 locale
- `vars`：变量插值表，可为空

查找顺序：**当前 locale → 别名 → fallback 链 → `c` 兜底**，整条链都找不到返回 `KeyNotFound`。

### 线程局部视图

先 `thread_locale_enable()`，该线程便拥有独立的配置副本，之后调用 `thread_*` 系列 API：

| 函数 | 说明 |
| --- | --- |
| `thread_locale_enable() -> Result<()>` | 为当前线程启用独立视图（继承全局当前配置） |
| `thread_locale_disable()` | 关闭当前线程的独立视图 |
| `thread_set_locale` / `thread_get_locale` | 同全局，仅作用于当前线程 |
| `thread_set_domain` / `thread_get_domain` | 同上 |
| `thread_set_locale_dir` / `thread_get_locale_dir` | 同上 |
| `thread_set_fallback_order` / `thread_get_fallback_order` | 同上 |
| `thread_load_locale_file` / `thread_load_locale_bin` | 加载到当前线程视图 |
| `thread_get_text` | 在当前线程视图中取文本 |

未 enable 时调用 `thread_*` 返回 `Error::ThreadNotEnabled`。

---

## 构建期 API（Rust）

### 编码（TOML → `.locale`）

```rust
encode_locale_file(&["a.toml", "b.toml"], out_dir, domain) -> Result<Vec<String>>
encode_locale_bin(&toml_bytes, out_dir, domain) -> Result<Vec<String>>
```

- 一次调用只编码一个 domain。
- 输出路径：`<out_dir>/<locale>/<domain>.locale`。
- `[alias]` 会被展开为实体文件拷贝（别名 `a = "b"` 会在 `out_dir/a/` 下生成同内容文件）。
- 会做冲突检测与静态引用环检测。

### 解码（`.locale` → TOML）

```rust
decode_locale_file(&[paths...], mode, out) -> Result<Vec<String>>
decode_locale_bin(&bytes, locale, mode, out) -> Result<Vec<String>>
infer_locale_domain(path) -> Result<(String, String)>
```

`Mode`（`DecodeMode`）取值：

| 模式 | 说明 |
| --- | --- |
| `DecodeMode::SingleFile` | 所有 locale + alias 输出到单个 TOML 文件；`out` 为文件路径 |
| `DecodeMode::Split` | 每个 locale 一个文件；`out` 为目录路径 |
| `DecodeMode::LangMergedAliasSplit` | 语言合并 + alias 分离；`out` 为目录路径 |

`.locale` 文件路径须形如 `.../<locale>/<domain>.locale`，locale 与 domain 由路径推断。

---

## 占位符语法

在 TOML 字符串值中：

| 语法 | 含义 |
| --- | --- |
| `${var:name}` | 变量插值，值从运行时 `vars` 表取 |
| `${locale:key}` | locale 引用，递归展开为目标 key 的文本 |

转义：`\$` 输出字面 `$`，`\\` 输出字面 `\`。其它转义 `\n` `\t` `\r` 亦支持。

占位符展开有最大深度保护（防动态环）。

---

## C / FFI API

导出符号均以 `qx_` 开头，成功返回 `0`（或非 NULL 指针），失败返回 `-1`（或 NULL），错误信息通过 `qx_last_error()` 获取。

### 字符串内存管理

- `qx_get_text` 等返回的 `char*` 须用 `qx_free_str(ptr)` 释放。
- `qx_get_locale_dir` 等返回的 `char**`（NULL 结尾）须用 `qx_free_str_list(ptr)` 释放。
- 错误串也须 `qx_free_str` 释放。

### 全局配置

```c
int      qx_set_locale(const char *tag);
char*    qx_get_locale();
int      qx_set_domain(const char *domain);
char*    qx_get_domain();
int      qx_set_locale_dir(const char **dirs);      // NULL 结尾
char**   qx_get_locale_dir();
int      qx_set_fallback_order(const char **order); // NULL 结尾
```

### 加载

```c
int qx_load_locale_file(const char *path, const char *locale, const char *domain);
int qx_load_locale_bin(const uint8_t *bytes, size_t len, const char *locale, const char *domain);
```

### 取文本

```c
char* qx_get_text(
    const char *key,
    const char *domain,   // NULL 用默认
    const char *locale,   // NULL 用默认
    const char **keys,    // 变量名数组，可为 NULL
    const char **values,  // 变量值数组，与 keys 等长
    size_t len
);
```

### 线程局部

```c
int    qx_thread_locale_enable();
void   qx_thread_locale_disable();
char*  qx_thread_get_text(...);  // 参数同 qx_get_text
```

### 其他

```c
char*  qx_version();
char*  qx_last_error();
void   qx_free_str(char *p);
void   qx_free_str_list(char **p);
```

### C 示例

```c
#include <stdio.h>

extern int   qx_set_locale_dir(const char **dirs);
extern int   qx_set_domain(const char *d);
extern int   qx_set_locale(const char *t);
extern char* qx_get_text(const char*, const char*, const char*, const char**, const char**, size_t);
extern char* qx_last_error();
extern void  qx_free_str(char*);

int main(void) {
    const char *dirs[] = { "./locales", NULL };
    qx_set_locale_dir(dirs);
    qx_set_domain("messages");
    qx_set_locale("zh-CN");

    const char *keys[]   = { "name" };
    const char *values[] = { "Alice" };
    char *s = qx_get_text("greeting", NULL, NULL, keys, values, 1);
    if (s) {
        printf("%s\n", s);
        qx_free_str(s);
    } else {
        char *err = qx_last_error();
        fprintf(stderr, "error: %s\n", err);
        qx_free_str(err);
    }
    return 0;
}
```

---

## 环境变量

| 变量 | 作用 |
| --- | --- |
| `QX_LOCALE_DIR` | 覆盖默认查找目录（`:` 分隔） |
| `QX_LOCALE_FALLBACK` | 覆盖默认回退顺序（`:` 分隔） |

默认查找目录（未设 `QX_LOCALE_DIR` 时）：

1. `$HOME/.local/share/qx-locale`
2. `/usr/share/qx-locale`

未显式调用 `set_locale` 时，初始 locale 从 `LANG` 推断，否则为 `c`。

---

## 错误类型

`qx_locale::Error` 为统一错误枚举，主要变体：

| 变体 | 场景 |
| --- | --- |
| `InvalidLocale` | locale 标签非法 |
| `InvalidDomain` | domain 非法（空、含路径分隔符等） |
| `InvalidKey` | key 非法（空） |
| `Parse` | TOML / 源解析失败 |
| `BadFormat` | `.locale` 二进制损坏或版本不符 |
| `RefCycle` | `${locale}` 静态引用环（编码期） |
| `ExpandCycle` | 运行期动态展开环 / 超深度 |
| `DuplicateKey` | 同 (locale, domain, key) 重复定义 |
| `KeyNotFound` | 查找链（含 `c` 兜底）均未命中 |
| `Io` | 文件 I/O 失败 |
| `ThreadNotEnabled` | 线程视图未 enable 就调用 `thread_*` |
| `Other` | 其他 |

---

## 查找与回退规则

1. **当前 locale**：先内存表，未命中则按需从 `locale_dirs` 加载对应 `<locale>/<domain>.locale`。
2. **别名**：编码期已展开为实体文件，运行期按实体 locale 查找。
3. **fallback**：
   - 若设置了自定义回退顺序，按顺序逐个查找（不叠加层级回退）；
   - 否则按 `_` 逐级回退（如 `zh_cn` → `zh`）。
4. **`c` 兜底**：最后尝试 `c` locale。

---

## 设计约束

- 不处理非 UTF-8 编码。
- `.locale` 文件不自述 locale / domain，由外部路径提供。
- TOML 与 `.locale` 语义可逆（不保证字节级一致）。
- 编码期会做：重键冲突检测、`${locale}` 静态环检测、别名链环检测。
