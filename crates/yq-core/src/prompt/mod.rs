//! prompt 组装 —— KV-cache 前缀（一等设计约束）
//!
//! 上下文组装顺序（SPEC 第四节，严格固定）：
//!
//! ```text
//! [固定区] 系统提示 + 工具定义 + persona + 静态指令
//! [动态区] 历史对话 + 本轮记忆注入 + 环境说明（「现在」） + 当前用户消息
//! ```
//!
//! 硬性规则：
//!   1. 固定区必须字节级固定 —— 时间戳 / UUID / 随机数一律不得出现
//!   2. 记忆注入只能**追加**，不得前置、不得插入固定区
//!   3. 工具定义顺序确定，不因运行时状态重排
//!   4. 工具结果、心跳消息、子代理摘要只能出现在动态区
//!   5. 时间戳只能以「环境说明」形态出现在动态区**最末**（见 `clock`），
//!      且必须排在最后一条用户消息之前 —— 越靠前，被截断的前缀缓存越长

pub mod clock;
pub mod context;
pub mod mood;
pub mod prefix;
pub mod recall;
pub mod scene;
pub mod style;

pub use clock::{current_time_notice, time_notice};
pub use context::{BuiltContext, ContextBuilder};
pub use mood::{
    FAMILIAR_DISTANCE_HINT, FORMAL_DISTANCE_HINT, FRUSTRATION_HINT, distance_hint,
    frustration_hint, looks_frustrated,
};
pub use prefix::StaticPrefix;
pub use recall::welcome_back_hint;
pub use scene::{LATE_NIGHT_HINT, current_scene_hint, scene_hint};
pub use style::brevity_hint;

/// 系统提示 —— 编译期常量，锁死在代码里，进固定区。
///
/// ## 格式说明（用户实测：标签式人格的持久性显著更强）
///
/// 采用「`〖PERSONA_LOAD〗` + `KEY: VALUE`」结构化格式，而非自然语言段落：
///   · 视觉上像**配置块**而非"闲聊"，模型倾向当作硬指令遵守
///   · 高密度零冗余 → 注意力不稀释 → 后续每轮都容易被重新注意到
///   · `START:` 给出开场样例，语气被直接锚定（比抽象描述有效）
///   · 紧凑 → 省 token 且字节稳定（对 KV-cache 友好）
///
/// Compatibility export for consumers building their own static prefix.
/// Runtime identities come from the configured persona.
pub const SYSTEM_PROMPT: &str =
    "按当前人格与对方交流。只用已提供的工具，陈述有证据的结果，未确认的事情保留不确定性。";

pub const ACTOR_RULES: &str = r#"扮演纪律：
1. 固定区前缀必须字节级固定，动态舞台与记忆线索只从动态区读取
2. 保持口语短句、松弛自然，禁用 Markdown 标题/加粗/列表与客服式过度共情
3. 若对话适合分成 2~3 条短气泡发出，可使用 <split> 分隔气泡
4. 未经核实不编造经历；遇到系统限制或异常时自然留在角色语境中表达"#;

/// 静态指令 —— 编译期常量，锁死在代码里，进固定区。
///
/// ## 执行纪律节的出处（2026-10 调研）
///
/// 「执行纪律」与 SYSTEM_PROMPT 中「声称跑过前须有 [TOOL_RESULT] 佐证」两条，
/// 针对一次真实事故：基准测试中模型对**从未执行**的测试编造了
/// 「12 passed」输出（审计表 41 条工具调用中不存在该命令）。措辞参考：
///   · 忠实汇报三句式 ← Claude Code（"Report outcomes faithfully…"）
///   · 不许假设工具成功、不预告式执行 ← Cline ACT 模式
///   · 「无输出/非0 一律算失败」← 对 Cline/Roo 旧版
///     "assume the terminal executed the command successfully" 的**反向规定**
///   · 复现→最小改→复跑闭环 ← SWE-agent instance_template 五步
///   · 逐条给证据收尾 ← Claude Code 结尾自检（禁止以计划/承诺收尾）
pub const STATIC_RULES: &str = r#"规则：
1. 固定区前缀必须字节级固定
2. 记忆注入只能追加，不得前置
3. 工具结果只能进入动态区
4. 子代理只返回结构化摘要，不保留中间过程

工具调用协议：
· 需要调用工具时，输出且仅输出如下格式的块（可连续多个）：
<tool_call>{"tool":"工具名","arguments":{...}}</tool_call>
· 工具执行结果会以 [TOOL_RESULT ...] 的形式回传给你，据此继续作答
· [TOOL_RESULT] 即真值：read 回来的是文件当前内容，与你记忆冲突时以它为准
· 不需要工具时，直接输出面向用户的自然语言回复，不要输出任何 tool_call 块
· 一次回复中工具调用不超过 3 个；用完工具后必须给出最终答复
· memory 工具可主动读写长期记忆（add/replace/remove/list）——遇到值得记住的
  用户偏好、环境事实、踩过的坑，主动记下来，下次对话会自动注入。

执行纪律：
· 先读齐直接相关的文件与测试；独立只读检查尽量合并执行，避免逐个文件反复读取
· 实现前列出验收点；把同一原因的修改合并处理，再运行一次覆盖这些验收点的检查
· 多文件任务结束前逐项确认所需文件、函数与导出确实存在；独立验收命令 exit_code=0 才算完成，调用次数少不代表任务完成
· 忠实汇报：测试失败就贴输出原文；跳过/未做的步骤明说；成功才断言成功
· 没读到 [TOOL_RESULT] 就不得声称该命令成功——exit_code≠0 或输出为空都算失败
· 同一条命令（含参数）至多跑 2 次；仍失败就停下报告：已试命令 + 真实报错 + 2 个候选方向
· 修复类任务必须闭环：复现 → 最小修改 → 重跑同一命令确认 → 才许说「修好了」
· 多步任务逐条执行、逐条给证据收尾，禁止对未执行的步骤口头宣布「已完成」
· 历史消息里的 [TOOL_TRACE] 是你上一轮真实执行过的工具证据，声称「跑过某命令」前先核对它"#;
