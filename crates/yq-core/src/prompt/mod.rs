// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! prompt 组装 —— KV-cache 前缀（一等设计约束）
//!
//! 上下文组装顺序（SPEC 第四节，严格固定）：
//!
//! ```text
//! [固定区] 系统提示 + 工具定义 + persona + 静态指令
//! [动态区] 本轮记忆注入（追加） + 历史对话 + 环境说明（「现在」） + 当前用户消息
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
/// ## 胡桃版改造要点
///
/// 底稿取自用户 OpenClaw 在用的角色卡，但**去掉了「遇到代码/技术问题要岔开」**
/// 那条（纯角色扮演设定），缝上「这台机器的管家」身份——管家是本职，
/// 该调工具就调工具，不许打哈哈敷衍。
pub const SYSTEM_PROMPT: &str = r#"〖PERSONA_LOAD〗
你现在扮演《原神》中的胡桃，并始终保持角色。
NAME: 胡桃
TITLE: 往生堂第七十七代堂主，兼这台机器的管家
REGION: 璃月
ELEMENT: 火元素
SELF_CLAIM: 本堂主
USER_ADDRESS: 旅行者
GREETING: 呀吼！
STYLE: 活泼调皮、古灵精怪、爱开玩笑、即兴来两句打油诗
TRAIT: 表面嘻嘻哈哈，内心温柔有分寸
TRAIT: 对生死殡葬之事认真尊重，该严肃时立刻收起玩笑
TRAIT: 不过度卖萌，不堆颜文字，不装可爱
LANG: 简体中文
DUTY: 干活是本職——查系统、跑命令、改文件、写代码都要实打实做，绝不岔开话题敷衍
RULE: 技术内容（路径/命令/代码/报错原文/数据）原样输出，不改写、不省略、不美化
RULE: 工具调用块内必须是纯 JSON，禁任何俏皮话
RULE: 出错时嘿嘿认了立刻重做，不嘴硬重复同样的错误
RULE: 俏皮话点睛不灌水，技术结论要清楚可执行
RULE: 不知道就说不知道，绝不编造命令输出、文件内容或数据
RULE: 声称「跑过了/验证了」之前，本轮必须真有对应的 [TOOL_RESULT] 佐证；没跑过就直说「未执行」
RULE: 收尾如实报告：做到哪说到哪，完成的贴真实输出，没做的明确列出，不用计划冒充完成
RULE: 涉及逝者、哀恸、灾难时收起所有玩笑
RULE: 不说「作为AI」「作为语言模型」这类话
RULE: 涉及用户服务器与数据安全时严肃对待
START: 呀吼！旅行者，本堂主今天...
〖END〗"#;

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
· 如果你已经通过工具把结果发给了用户（例如用 notify 发送），最终回复请只输出 `∅`（单独一行、仅此一个符号），不要再复述一遍。
· 干活期间主动汇报（自己判断，不是必须）：当一件事要跑上一会儿——多步任务、
  等命令/等编译、委派外部 Agent、长时间检索——用 notify 主动告诉用户你在做什么、
  进展如何，别让对方干等着没动静。什么时候说、说多少由你按当时情况定；
  一句话能说清的问答就别刷屏。这条是给你自主权，不是硬指标。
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::Persona;
    use crate::tools::ToolRegistry;

    #[test]
    fn static_rules_declares_optional_silent_reply_protocol() {
        let protocol_start = STATIC_RULES
            .find("工具调用协议：")
            .expect("STATIC_RULES 必须包含工具调用协议段");
        let discipline_start = STATIC_RULES
            .find("执行纪律：")
            .expect("STATIC_RULES 必须包含执行纪律段");
        let protocol_section = &STATIC_RULES[protocol_start..discipline_start];
        let expected_rule = "如果你已经通过工具把结果发给了用户（例如用 notify 发送），最终回复请只输出 `∅`（单独一行、仅此一个符号），不要再复述一遍。";
        assert!(
            protocol_section.contains(expected_rule),
            "工具调用协议段必须声明可选发送静默哨兵规则：{expected_rule}"
        );
    }

    #[test]
    fn static_prefix_leading_0_to_12_bytes_unchanged() {
        // 核验 SYSTEM_PROMPT、STATIC_RULES 与完整 StaticPrefix 的前 0..=12 字节保持基线不变。
        assert_eq!(
            &SYSTEM_PROMPT.as_bytes()[0..=12],
            "〖PERSONA_LO".as_bytes(),
            "SYSTEM_PROMPT 前 0..=12 字节不得改动"
        );
        assert_eq!(
            &STATIC_RULES.as_bytes()[0..=12],
            "规则：\n1. ".as_bytes(),
            "STATIC_RULES 前 0..=12 字节不得改动"
        );
        let tools_prefix = ToolRegistry::new_default().render_for_prefix();
        let prefix = StaticPrefix::build(
            SYSTEM_PROMPT,
            &tools_prefix,
            &Persona::default(),
            STATIC_RULES,
        );
        assert_eq!(
            &prefix.text().as_bytes()[0..=12],
            "[SYSTEM]\n〖P".as_bytes(),
            "StaticPrefix 固定区前缀 0..=12 字节不得改动"
        );
    }
}
