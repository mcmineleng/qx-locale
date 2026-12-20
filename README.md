# qx-locale

一个小小的国际化库。构建期把 TOML 翻成 MessagePack（`.locale`）二进制，运行期查表取字符串。Rust 原生用 rlib，C/C++ 走 cdylib。两个坑先说清楚：**绝不 panic**，**一律 UTF-8**。本文按 0.2.0 的实际能力写。

## 先说一句：为什么又造了个 i18n 轮子

我知道，Rust 和 C/C++ 圈子里的 i18n 库早就一抓一大把，gettext、fluent 一堆，再来一个确实欠揍。但这东西我是真憋出来的，不是闲的。转了一圈，市面上没一个合我心意的，卡我的就那么几个点：

- **翻译源格式我想自己说了算。** 我不想迁就谁家的专用格式，也不想为了迁就工具去改我的目录结构。就想要一个能手写、能进版本控制、人看着也舒服的源格式——所以我选了 TOML，直白、注释友好、diff 干净。
- **翻译文件的存放路径我也想自己定。** 很多库把路径、布局都给你焊死了，想按自己的项目结构摆都不行。这儿你爱放哪放哪，`QX_LOCALE_DIR` 或者代码里 `set_locale_dir` 一指就完事。
- **我要的是类 GNU 那种"独立的翻译文件"，不是把字符串全塞进二进制。** 这一点是硬需求。纯 builtin 的方案改一句文案就得重编译、重新发版，运维和翻译同事都得跟着受罪。我想要 gettext 那个味儿：翻译是独立文件，改了就能热替换，程序不用动。所以才有了构建期编译出 `.locale`、运行期按路径去读这套流程。

- **但我偏偏又不想直接用 GNU gettext 本身——因为我要的是真正跨平台，不是"GNU 专用"。** gettext 这套东西骨子里是冲着 Unix 去的，跑在 Windows 上、塞进 Android 里就是各种别扭，很多人做 i18n 方案压根就没把这两个平台当回事。我的项目是要跨出去的，Windows、Android 都得老老实实能跑，不能换个系统就抓瞎。所以干脆自己把这套翻译文件的加载、查找、回退逻辑捏一遍，不绑任何平台的脏活，纯 Rust + 一层薄薄的 C 接口，哪儿都能编、都能用。

至于 C/POSIX 走内置硬编码表，那是另一码事——这其实也是跟 GNU gettext 学的：它约定 `C`/`POSIX` 这两个特殊 locale 直接内置在程序里、不去读外部文件，我也照搬了这个思路。所以它跟上面说的"主体走独立文件"并不冲突：普通语言走独立 `.locale` 文件，唯独这俩特殊 locale 焊进程序，语义和 gettext 对齐。

说白了：想要一个源格式自己挑、路径自己摆、翻译还是独立文件能随时换的库，翻遍了没有，那就自己写一个。就这么点动机。如果你也被别的库别扭过，希望能省你点事。

## 丑话说在前头：现在是什么状态

这项目目前还在 **beta、实验初期**，别指望它是那种久经考验、生产级稳如老狗的东西。它已经在我自己手头几个项目里实装着跑，够我用，但我得把丑话说前头：

- **不保证性能非常非常好。** 够用、没做啥离谱的浪费，但没为极致吞吐专门调优过，别拿它去扛极端高并发的场景还不做基准测试。
- **不保证一定非常非常稳定。** API 和行为在 0.x 阶段还可能动，边界情况或许还有坑，升级前自己看一眼 changelog。
- **也不保证编码、解码一定非常非常快。** `.locale` 的编解码是能跑、正确优先，不是为了刷 benchmarks 写的。

总而言之：自用没问题，上生产请自己先掂量、先测。要是你在真用，欢迎提 issue 和 PR，一起把它磨稳。

---

## Rust 原生（rlib）

### 装上

```toml
[dependencies]
qx-locale = "0.2"
```

### 翻译文件长啥样

先写 TOML。一个文件里可以放多个 locale，也支持别名：

```toml
[locale.en]
greeting = "Hello, ${var:name}!"
bye = "Goodbye"

[locale.zh]
greeting = "你好，${var:name}！"
bye = "再见"

# C / POSIX 不生成翻译文件，编码期就变成内置硬编码表了
[locale.C]
greeting = "Hello"
bye = "Bye"

[alias]
zh_cn = "zh"
```

几点容易踩的：

- `C` 和 `POSIX` 是内置的，你最多给一个，给了也不产出 `.locale` 文件。
- `[alias]` 里的别名在编码时会直接展开成实体文件的拷贝，运行期不再做别名跳转。

### 构建期：TOML 编译成二进制

一般写个 `build.rs` 或者一次性工具跑一下：

```rust
use qx_locale::{encode_locale_file, EncodeResult};

fn main() -> qx_locale::Result<()> {
    // 输出到 ./locales/<locale>/<domain>.locale
    let EncodeResult { written_files, builtin } =
        encode_locale_file(&["messages.toml"], "./locales", "messages")?;
    for p in written_files {
        println!("written: {p}");
    }
    // builtin 是 C/POSIX 那张内置表（key -> 文本）
    Ok(())
}
```

注意一次调用只编码**一个 domain**，别指望它扫目录。编码阶段会顺手帮你查几类错误：重复 key、`${locale}` 的静态环、别名链成环——有问题直接返回 Err，不用等运行期炸。

那个 `builtin` 怎么落地？用 `render_builtin_rs(&builtin, "qx_builtin")` 生成一段 `match` 源码，嵌进你的程序里，运行期取 C/POSIX 文本就从这儿拿，不查文件。

### 运行期：取字符串

```rust
use std::collections::HashMap;
use qx_locale::{set_locale, set_locale_dir, set_domain, get_text};

fn main() -> qx_locale::Result<()> {
    set_locale_dir(&["./locales".into()])?;
    set_domain("messages")?;
    set_locale("zh-CN.UTF-8")?;   // 存成 zh_cn.UTF-8，后缀保留，查表时再剥掉

    let mut vars = HashMap::new();
    vars.insert("name".into(), "Alice".into());

    let s = get_text("greeting", None, None, &vars)?;
    println!("{s}");              // 你好，Alice！
    Ok(())
}
```

查找顺序是：当前 locale → 别名（已经展开成实体了）→ fallback 链。整条链都没命中就返回 `Error::KeyNotFound`。顺带一提，0.2.0 不会在链尾再偷偷去查 C 的翻译文件，C 文本走内置表。

### 常用 API

全局配置这套，看名字基本就知道干嘛：

- `set_locale` / `get_locale` —— 设/读当前 locale。**后缀会保留**，`zh-CN.UTF-8` 存进去是 `zh_cn.UTF-8`，取出来还带 `.UTF-8`。想拿纯查表 key 用 `locale_match_key`。
- `get_system_locale` —— 探测系统 locale，原样返回，可能是 `C` 或 `POSIX`。
- `set_domain` / `get_domain`
- `set_locale_dir` / `get_locale_dir` —— 设目录会顺手清掉已加载的缓存。
- `set_fallback_order` / `get_fallback_order` —— 设回退顺序时非法项会被忽略并报错。

手动加载数据：

- `load_locale_file(path, locale, domain)`
- `load_locale_bin(&[u8], locale, domain)`

取文本就一个函数：

```rust
get_text(key, domain: Option<&str>, locale: Option<&str>, vars: &HashMap<String, String>)
    -> Result<String>
```

`domain`/`locale` 传 `None` 就是用默认的、当前的。

### 一次查一堆：批量查询

一个界面经常要一次性取十几条文案，挨个 `get_text` 又啰嗦又亏（每条都走一遍查找链）。批量接口一次丢一串 key 进去，返回一整包：

```rust
use qx_locale::{get_batch_text, BatchVars};
use std::collections::HashMap;

let mut g = HashMap::new();
g.insert("app".into(), "MyApp".into());
let vars = BatchVars::with_global(g);   // 整批通用变量

let res = get_batch_text(
    &["greeting", "bye", "no_such_key"],
    None, None, &vars,
)?;

for (k, v) in res.iter_ordered() { /* 成功的，按查询顺序 */ }
for (k, e) in res.iter_errors_ordered() { /* 失败的单独在这 */ }
```

这里有个我觉得挺重要的设计：**部分成功语义**。某个 key 查不到、展开成环、变量没定义，只会被记进 `res.errors`，其余 key 照常返回——不会一颗老鼠屎坏了一锅粥。只有全局性的错（比如 domain 非法）才让整批直接返回 `Err`。`BatchResult` 保证：每个查询 key 要么在 `map`（成功）、要么在 `errors`（失败），不重不漏，`order` 保留你去重的查询顺序。

变量还分两级：`global` 是整批通用的，`per_key` 能按 key 覆盖，同名时 key 级优先——适合"整页共用一个 app 名，个别 key 单独换词"的场景。

线程局部版 `thread_get_batch_text` 用法一样，记得先 `thread_locale_enable()`。

### 线程局部视图

多线程各用各的语言时，先在当前线程 `thread_locale_enable()`，它会拷贝一份全局快照当起点，之后这线程的改动互不影响。一整套 `thread_*` 都有，跟全局那套一一对应：`thread_set_locale`、`thread_set_domain`、`thread_set_locale_dir`、`thread_set_fallback_order`、`thread_load_locale_file/bin`、`thread_get_text`，还有对应的 getter。

```rust
use qx_locale::{thread_locale_enable, thread_set_locale, thread_get_text};
use std::collections::HashMap;

thread_locale_enable()?;
thread_set_locale("en")?;
let s = thread_get_text("bye", None, None, &HashMap::new())?;
```

没 enable 就调 `thread_*` 会返回 `Error::ThreadNotEnabled`。用完记得 `thread_locale_disable()`。

### 构建期还能干别的

除了编码，`encode_locale_bin`、`decode_locale_file/bin`（读回来调试用）、`infer_locale_domain(path)` 从路径反推 locale 和 domain 都有。解码模式 `DecodeMode` 有三种：`SingleFile`、`Split`、`LangMergedAliasSplit`，一般你用不到，知道有就行。

### 规范化小工具

```rust
use qx_locale::{canonical_locale, locale_match_key};
canonical_locale("zh-CN.UTF-8")?;  // "zh_cn.UTF-8"（留后缀）
locale_match_key("zh-CN.UTF-8")?;  // "zh_cn"（去后缀，查表用）
```

### 占位符语法

- `${var:name}` —— 插运行期传进来的变量。
- `${locale:key}` —— 引用另一条翻译，递归展开。

转义：`\$` → `$`，`\\` → `\`，另外认 `\n` `\t` `\r`。展开有 64 层深度保护，防止你写出互相引用把栈搞爆。

### 错误类型

`Error` 枚举：`InvalidLocale` / `InvalidDomain` / `InvalidKey` / `Parse` / `BadFormat` / `RefCycle` / `ExpandCycle` / `DuplicateKey` / `KeyNotFound` / `Io` / `ThreadNotEnabled` / `Other`。

### 环境变量

- `QX_LOCALE_DIR` —— 覆盖查找目录，`:` 或 `;` 分隔（Windows 也认 `;`）。
- `QX_LOCALE_FALLBACK` —— 覆盖回退顺序。

不设的话默认目录：Unix 是 `~/.local/share/qx-locale` 和 `/usr/share/qx-locale`；Windows 是 `LOCALAPPDATA`/`APPDATA`/`ProgramData` 下的 `qx-locale`。

---

## C / C++（cdylib + 头文件）

### 先跑起来

```c
#include "qx_locale.h"
#include <stdio.h>

int main(void) {
    const char *dirs[] = { "./locales", NULL };
    qx_set_locale_dir(dirs);
    qx_set_domain("messages");
    qx_set_locale("zh-CN");       /* 存成 zh_cn */

    const char *keys[]   = { "name" };
    const char *values[] = { "Alice" };
    char *s = qx_get_text("greeting", NULL, NULL, keys, values, 1);
    if (s) {
        printf("%s\n", s);
        qx_free_str(s);
    } else {
        char *e = qx_last_error();
        fprintf(stderr, "err: %s\n", e);
        qx_free_str(e);
    }
    return 0;
}
```

编译链接：

```bash
gcc main.c -I. -L./target/release -lqx_locale -o demo
export LD_LIBRARY_PATH=./target/release      # 跑之前
```

Windows 把 import lib 链上、dll 丢 exe 旁边；macOS 用 `.dylib` + `DYLD_LIBRARY_PATH`。

### 三条铁律，别违反

1. **谁分配谁释放。** 返回的 `char*` / `char**` 必须用 `qx_free_str` / `qx_free_str_list` 释放，**千万别用 `free()`**——跨分配器释放是 UB。
2. **入参必须 UTF-8、`\0` 结尾。** 传非 UTF-8 会直接报错。
3. **判空。** `int` 返回 `0` 成功、`-1` 失败；指针返回 `NULL` 失败。想知道细节就调 `qx_last_error()`，它返回的也得 free。

### 都导出了哪些符号（0.2.0 一共 30 个）

版本/错误/内存：`qx_version`、`qx_last_error`、`qx_free_str`、`qx_free_str_list`。

全局配置：`qx_set_locale`、`qx_get_locale`、`qx_get_system_locale`、`qx_set_domain`、`qx_get_domain`、`qx_set_locale_dir`、`qx_get_locale_dir`、`qx_set_fallback_order`、`qx_get_fallback_order`。

加载：`qx_load_locale_file`、`qx_load_locale_bin`。

取文本：`qx_get_text`、`qx_get_batch_text`。

线程局部：`qx_thread_locale_enable` / `qx_thread_locale_disable`，以及 `qx_thread_get_system_locale`、`qx_thread_set_locale` / `qx_thread_get_locale`、`qx_thread_set_domain` / `qx_thread_get_domain`、`qx_thread_set_locale_dir` / `qx_thread_get_locale_dir`、`qx_thread_set_fallback_order` / `qx_thread_get_fallback_order`、`qx_thread_load_locale_file` / `qx_thread_load_locale_bin`、`qx_thread_get_text`、`qx_thread_get_batch_text`。

想只暴露 ABI 1 的老符号做兼容校验的话，include 之前 `#define QX_LOCALE_ABI_1`。

### 一次查一堆：批量查询

跟 Rust 那边配套的批量接口。一次给一串 key，返回一块**同序、同长**的串数组（NULL 结尾），用 `qx_free_str_list` 释放：

```c
const char *keys[] = { "greeting", "bye", "no_such_key", NULL };
char **out = qx_get_batch_text(keys, NULL, NULL, NULL);
if (out) {
    for (size_t i = 0; out[i]; i++) {
        if (out[i])      puts(out[i]);          /* 有翻译 */
        else             puts("(missing)");     /* 这个 key 缺失/失败，槽位是 NULL */
    }
    qx_free_str_list(out);
}
```

采用的是**部分成功语义**：某个 key 缺失或展开失败，对应槽位写 `NULL`，其余照常返回；只有全局性的错（domain 非法之类）才整批返回 `NULL`，细节用 `qx_last_error()` 看。所以判空要按槽位来，别看到数组非空就以为每个都有值。

变量走 `QxBatchVars`：全局变量给一组 `global_keys/global_values/global_count`；要按 key 覆盖就填 `per_key`（`QxKeyVars` 数组，每个指定目标 key + 它自己的一组变量），key 级同名优先于 global。没变量直接传 `NULL`。线程局部版是 `qx_thread_get_batch_text`，同样先 `qx_thread_locale_enable`。

### 线程里怎么用

```c
static void* worker(void *arg) {
    const char *lang = (const char*)arg;
    qx_thread_locale_enable();        /* 先启用，继承当时的全局快照 */
    qx_thread_set_locale(lang);
    qx_thread_set_domain("messages");
    char *s = qx_thread_get_text("greeting", NULL, NULL, NULL, NULL, 0);
    if (s) {
        printf("[%s] %s\n", lang, s);
        qx_free_str(s);
    }
    qx_thread_locale_disable();
    return NULL;
}
```

没 enable 就调 `qx_thread_*` 会失败（`ThreadNotEnabled`）。每个线程各管各的，`enable` 那一刻拷贝当时的全局配置当起点。

### 变量插值

```c
const char *k[] = { "name", "count" };
const char *v[] = { "Alice", "3" };
char *s = qx_get_text("hello", NULL, NULL, k, v, 2);
```

`keys` / `values` 是并行数组，长度 `len`。`values[i]` 传 `NULL` 当空串处理，`keys[i]` 传 `NULL` 就跳过这个。没变量就传 `NULL, NULL, 0`。`${locale:key}` 那种引用由数据决定，C 侧不用管（深度上限 64）。

### 拿错误信息

```c
char *s = qx_get_text("missing", NULL, NULL, NULL, NULL, 0);
if (!s) {
    char *e = qx_last_error();
    fprintf(stderr, "%s\n", e);
    qx_free_str(e);
}
```

`qx_last_error()` 是线程局部的，每次调用前库会清空，所以拿到的永远是最近一次失败的信息。

### 释放字符串数组

```c
char **dirs = qx_get_locale_dir();
if (dirs) {
    for (size_t i = 0; dirs[i]; i++) puts(dirs[i]);
    qx_free_str_list(dirs);
}
```

没设置过就返回 `NULL`（不是那种空数组），记得判空。

### C++ 想要 RAII 的话，自己包一层

头文件只是 C 接口，C++ 里顺手包一下省心：

```cpp
#include "qx_locale.h"
#include <string>
namespace qx {
inline std::string last_error(){
    char*e=qx_last_error(); std::string s=e?e:""; qx_free_str(e); return s;
}
class Str {
    char *p_;
public:
    explicit Str(char*p):p_(p){}
    ~Str(){ if(p_) qx_free_str(p_); }
    Str(const Str&)=delete; Str& operator=(const Str&)=delete;
    const char* c_str() const { return p_?p_:""; }
    explicit operator bool() const { return p_; }
};
inline Str get_text(const char*key,const char*dom=nullptr,const char*loc=nullptr){
    return Str(qx_get_text(key,dom,loc,nullptr,nullptr,0));
}
class ThreadView {
public:
    ThreadView(){ if(qx_thread_locale_enable()!=0) throw std::runtime_error(last_error()); }
    ~ThreadView(){ qx_thread_locale_disable(); }
    ThreadView(const ThreadView&)=delete; ThreadView& operator=(const ThreadView&)=delete;
};
}
```
