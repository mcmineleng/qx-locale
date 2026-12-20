/*
 * qx_locale.h — C / FFI 绑定头文件 for qx-locale
 * ============================================================================
 * 本头文件同时承载两个 ABI 版本：
 *
 *   - 0.1.0（老版，已发布）：17 个导出符号，见下方 `QX_ABI_0_1` 区块。
 *   - 0.2.0（当前，未发布）：在 0.1.0 基础上新增符号，见 `QX_ABI_0_2` 区块。
 *     本版包含批量查询接口（qx_get_batch_text / qx_thread_get_batch_text）。
 *
 * 两版**已存在的函数签名完全一致**（参数/返回类型均未变），0.2.0 纯增量，
 * 因此在源码层面是 ABI 向后兼容的：为 0.1.0 编译的 C 代码可直接链接 0.2.0 的
 * cdylib；反之则不行（0.1.0 库缺少 0.2.0 新增符号，链接会 undefined）。
 *
 * ── 如何选择版本 ────────────────────────────────────────────────────
 *   * 默认（不定义任何宏）：暴露 **0.2.0** 全量符号（推荐）。
 *   * 若只想看到 0.1.0 的老符号（例如校验老代码兼容性）：
 *         #define QX_LOCALE_ABI_1 1
 *     再 #include 本头。此时仅声明 0.1.0 的 17 个符号。
 *   * 也可手动 #define QX_LOCALE_ABI 0x000200 之类，但一般用上面开关即可。
 *
 * ── 内存约定（务必遵守）──────────────────────────────────────────────
 *   * 凡返回 `char *` / `char **` 的函数，其堆内存由库分配，调用方 **必须**
 *     用 qx_free_str() / qx_free_str_list() 释放，不得用 free()/delete。
 *   * 返回 `int` 的一律：0 成功，-1 失败（细节见 qx_last_error()）。
 *   * 返回指针的：NULL 通常表示“未设置/出错”，用 qx_last_error() 取详情。
 *   * 所有入参字符串必须是合法 UTF-8、NUL 结尾；库一律按 UTF-8 处理。
 *
 * ── locale 语义 ────────────────────────────────────────────────────
 *   * 0.1.0：set/get 的 locale 做“宽松规范化”（`-`→`_`、小写、忽略编码后缀），
 *     不保留 `.encoding`。
 *   * 0.2.0：set/get 的 locale **保留编码后缀**（如 `zh_cn.UTF-8`）；查找文件/表
 *     时才剥离 `.encoding`、`-`→`_`、转小写后匹配。行为差异仅在你传入/读回带
 *     编码后缀的标签时体现。
 *   * C / POSIX 为伪 locale：不走翻译文件。0.1.0 会回退到 `c` 翻译文件；
 *     0.2.0 不再产/查 C 翻译文件，改由调用方按内置硬编码表自行处理。
 *
 * ── 批量查询语义（0.2.0 新增）──────────────────────────────────────
 *   * qx_get_batch_text / qx_thread_get_batch_text 采用**部分成功**语义：
 *     单个 key 查不到 / 展开失败，只在结果数组对应槽位写 NULL，其余 key 照常
 *     返回。仅当发生“全局性错误”（如 domain/locale 非法、线程未 enable）时，
 *     整批才返回 NULL（用 qx_last_error() 取详情）。
 *
 * ── 线程安全 ───────────────────────────────────────────────────────
 *   * 全局 API（qx_*）内部加锁，可跨线程调用。
 *   * 线程局部 API（qx_thread_*）需先 qx_thread_locale_enable()，仅对调用线程
 *     生效；用后 qx_thread_locale_disable()。未 enable 调用 thread_* 返回错误。
 * ============================================================================
 */

#ifndef QX_LOCALE_H
#define QX_LOCALE_H

/* ── 版本选择 ─────────────────────────────────────────────────────── */
/* 若外部定义了 QX_LOCALE_ABI_1，则锁定 0.1.0 ABI（仅老符号）；否则默认 0.2.0。 */
#if defined(QX_LOCALE_ABI_1)
#  define QX_ABI_VERSION 0x00010000u /* 0.1.0 */
#else
#  define QX_ABI_VERSION 0x00020000u /* 0.2.0（默认） */
#endif

/* 便捷判断宏 */
#define QX_ABI_0_1 (QX_ABI_VERSION <= 0x00010000u)
#define QX_ABI_0_2 (QX_ABI_VERSION >= 0x00020000u)

#ifdef __cplusplus
extern "C" {
#endif

#include <stddef.h>   /* size_t */
#include <stdint.h>   /* uint8_t */

/* ============================================================================
 * 公共区块：0.1.0 与 0.2.0 签名完全一致，两版都有
 * ========================================================================== */

/* ---- 版本 / 错误 ---- */

/* 返回库版本字符串（如 "0.1.0" / "0.2.0"）。返回串须 qx_free_str 释放。 */
char *qx_version(void);

/* 取当前线程最近一次错误描述。返回串须 qx_free_str 释放；无错误返回空串（非 NULL）。 */
char *qx_last_error(void);

/* 释放由本库返回的单串。p 为 NULL 时安全空操作。 */
void qx_free_str(char *p);

/* 释放由本库返回的字符串数组（NULL 结尾）。p 为 NULL 时安全空操作。 */
void qx_free_str_list(char **p);

/* ---- 全局 locale / domain / 目录 ---- */

/* 设置当前 locale。返回 0 成功，-1 失败。
 * 0.1.0：宽松规范化（`-`→`_`、小写、忽略编码后缀）。
 * 0.2.0：保留编码后缀（主体规范化，`.xxx` 原样保留）。 */
int  qx_set_locale(const char *tag);

/* 获取当前 locale。返回串须 qx_free_str 释放；失败返回 NULL。
 * 0.2.0 起可能带回编码后缀（如 "zh_cn.UTF-8"）。 */
char *qx_get_locale(void);

/* 设置默认 domain（不能为空、含 '/' 或 '\'）。返回 0/-1。 */
int  qx_set_domain(const char *d);

/* 获取当前 domain。返回串须 qx_free_str 释放；失败返回 NULL。 */
char *qx_get_domain(void);

/* 设置查找目录。dirs 为 **NULL 结尾** 的字符串数组。返回 0/-1。 */
int  qx_set_locale_dir(const char *const *dirs);

/* 获取查找目录。返回 NULL 结尾字符串数组，用 qx_free_str_list 释放；失败 NULL。 */
char **qx_get_locale_dir(void);

/* 设置回退顺序。order 为 NULL 结尾字符串数组。非法项忽略但不中断；返回 0/-1。 */
int  qx_set_fallback_order(const char *const *order);

/* ---- 加载 ---- */

/* 从 .locale 文件路径加载到指定 (locale, domain)。返回 0/-1。 */
int  qx_load_locale_file(const char *path,
                         const char *locale,
                         const char *domain);

/* 从内存中的 .locale 二进制加载。bytes 可读 len 字节。返回 0/-1。 */
int  qx_load_locale_bin(const uint8_t *bytes,
                        size_t len,
                        const char *locale,
                        const char *domain);

/* ---- 取文本 ---- */

/* 取文本。
 *   key    : 待查键（非空）。
 *   domain : NULL 表示用当前 domain。
 *   locale : NULL 表示用当前 locale。
 *   keys / values : 长度 len 的并行数组，构成插值变量表；可为 NULL。
 *                   values[i] 为 NULL 视为空串。
 * 返回：翻译并展开后的 UTF-8 串（须 qx_free_str 释放）；失败 NULL。
 * 查找顺序：
 *   0.1.0：当前 locale → 别名 → fallback 链 → c 兜底。
 *   0.2.0：当前 locale → 别名 → fallback 链（不再查 c 翻译文件，C/POSIX 交调用方硬编码）。 */
char *qx_get_text(const char *key,
                  const char *domain,
                  const char *locale,
                  const char *const *keys,
                  const char *const *values,
                  size_t len);

/* ---- 线程局部（两版共有：enable/disable/get_text）---- */

/* 启用当前线程的线程局部视图（继承全局当前配置）。返回 0/-1。 */
int  qx_thread_locale_enable(void);

/* 关闭当前线程的线程局部视图。 */
void qx_thread_locale_disable(void);

/* 线程局部取文本，参数语义同 qx_get_text。未 enable 调用返回 NULL。 */
char *qx_thread_get_text(const char *key,
                         const char *domain,
                         const char *locale,
                         const char *const *keys,
                         const char *const *values,
                         size_t len);

/* ============================================================================
 * 0.2.0 新增区块（仅当 QX_ABI_0_2 时声明）
 * 这些符号在 0.1.0 的 cdylib 中不存在——若链接 0.1.0 库却调用它们会 undefined。
 * ========================================================================== */
#if QX_ABI_0_2

/* ---- 系统 locale 探测（屏蔽平台差异，原样返回，可能是 "C"/"POSIX"）---- */
char *qx_get_system_locale(void);                 /* 全局 */
char *qx_thread_get_system_locale(void);          /* 线程局部 */

/* ---- 读取回退顺序（0.1.0 只有 setter，没有 getter）---- */
/* 返回 NULL 结尾字符串数组（用 qx_free_str_list 释放）；未设置返回 NULL。 */
char **qx_get_fallback_order(void);

/* ---- 线程局部：完整 setter/getter（0.1.0 未导出这些）---- */
int    qx_thread_set_locale(const char *tag);
char  *qx_thread_get_locale(void);
int    qx_thread_set_domain(const char *d);
char  *qx_thread_get_domain(void);
int    qx_thread_set_locale_dir(const char *const *dirs);
char **qx_thread_get_locale_dir(void);
int    qx_thread_set_fallback_order(const char *const *order);
char **qx_thread_get_fallback_order(void);
int    qx_thread_load_locale_file(const char *path,
                                  const char *locale,
                                  const char *domain);
int    qx_thread_load_locale_bin(const uint8_t *bytes,
                                 size_t len,
                                 const char *locale,
                                 const char *domain);

/* ---- 批量查询（0.2.0 新增）---- */

/* 单个 key 的 per-key 变量覆盖段。
 * 与本批全局变量表配合：key 级同名变量优先于 global。 */
typedef struct QxKeyVars {
    const char          *key;      /* 目标 key（与批量查询 keys 中的某项精确匹配） */
    const char *const   *keys;     /* 该 key 的变量名数组（NULL 结尾） */
    const char *const   *values;   /* 与 keys 平行的值数组，长度 count */
    size_t               count;    /* 长度 */
} QxKeyVars;

/* 批量变量表。
 *   global_*  : 本批所有 key 通用的变量（可为 NULL / count=0，表示无全局变量）。
 *   per_key   : per-key 覆盖数组，长度 per_key_count（可为 NULL 表示无覆盖）。
 *               per_key[i].key 命中某查询 key 时，其同名变量优先于 global。
 * 整个 vars 可为 NULL（等价于“无全局变量、无 per-key 覆盖”）。 */
typedef struct QxBatchVars {
    const char *const   *global_keys;
    const char *const   *global_values;
    size_t               global_count;
    const QxKeyVars     *per_key;
    size_t               per_key_count;
} QxBatchVars;

/* 批量取文本（全局）。
 *   keys   : NULL 结尾的 key 数组；查询顺序即返回顺序，重复 key 只查一次。
 *   domain : NULL 表示用当前 domain。
 *   locale : NULL 表示用当前 locale。
 *   vars   : 变量表，可为 NULL（无变量）。见 QxBatchVars。
 * 返回：与 keys **同序、同长**的 UTF-8 串数组（NULL 结尾），用 qx_free_str_list 释放。
 *   - 某槽位为非 NULL：该 key 查到并展开后的文本。
 *   - 某槽位为 NULL  ：该 key 查不到 / 展开失败（局部错误，其余 key 不受影响）。
 *   - 整批返回 NULL  ：发生全局性错误（如 domain/locale 非法），用 qx_last_error() 取详情。
 * 注：values[i] 为 NULL 视为空串；per-key 与 global 同名变量，key 级优先。 */
char **qx_get_batch_text(const char *const   *keys,
                         const char          *domain,
                         const char          *locale,
                         const QxBatchVars   *vars);

/* 线程局部批量取文本。需先 qx_thread_locale_enable()，否则整批返回 NULL。
 * 返回/释放/槽位语义同 qx_get_batch_text。 */
char **qx_thread_get_batch_text(const char *const   *keys,
                                 const char          *domain,
                                 const char          *locale,
                                 const QxBatchVars   *vars);

#endif /* QX_ABI_0_2 */

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* QX_LOCALE_H */
