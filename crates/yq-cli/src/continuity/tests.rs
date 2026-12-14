use super::*;
use yq_memory::continuity::Kind;

fn check(input: &str, kind: Kind, key: &str, facet: &str) {
    let hits = signals::extract(input);
    assert_eq!(hits.len(), 1, "{input}: {hits:?}");
    let (change, fragment) = &hits[0];
    assert_eq!(
        (change.kind, change.topic.as_str(), change.facet.as_str()),
        (kind, key, facet)
    );
    assert!(input.contains(fragment));
}

#[test]
fn explicit_inputs_are_typed_and_normalized() {
    check("关于书房灯，我决定采用暖白。", Kind::Decided, "书房灯", "");
    check(
        "我的常用编辑器改成了 Neovim。",
        Kind::Decided,
        "常用编辑器",
        "",
    );
    check("以后叫我泉生。", Kind::Decided, "称呼", "");
    check(
        "我撤回星海画集的封面决定，先别印。",
        Kind::Withdrawn,
        "星海画集",
        "封面",
    );
    check("下次聊到墨盒时，提醒我把盖子拧紧。", Kind::Open, "墨盒", "");
    check("关于墨盒，不用再提醒了。", Kind::Cancelled, "墨盒", "");
    check("关于墨盒，我已经做完了。", Kind::Done, "墨盒", "");
    check("我第一次去无锡，雨下个不停。", Kind::Episode, "", "");
    check("以后我说 RooM ，指的是书房灯。", Kind::Named, "room", "");
    assert_eq!(
        signals::extract("以后我说 RooM ，指的是书房灯。")[0]
            .0
            .target
            .as_deref(),
        Some("书房灯")
    );
}

#[test]
fn distinct_unicode_spans_and_revoked_suffixes_do_not_mix() {
    let inputs = signals::extract("🔖 封面颜色。春江画册选用棕红色，春溪画册选用苍绿色。");
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].1, "春江画册选用棕红色");
    assert_eq!(inputs[1].1, "春溪画册选用苍绿色");
    let corrected = signals::extract("春溪画册改成月白，原来的苍绿色作废。");
    assert_eq!(corrected.len(), 1);
    assert_eq!(corrected[0].1, "春溪画册改成月白");
    let batch = (0..9)
        .map(|i| format!("项目{i}改成新版。"))
        .collect::<String>();
    assert!(signals::extract(&batch).is_empty());
}

#[test]
fn standalone_withdrawal_is_not_a_replacement_suffix() {
    for input in [
        "关于雾山摄影，之前的决定作废。",
        "雾山摄影, 之前的决定作废！",
    ] {
        check(input, Kind::Withdrawn, "雾山摄影", "");
        assert!(signals::extract(input)[0].1.ends_with("之前的决定作废"));
    }
    check(
        "关于雾山摄影的封面，之前的决定作废。",
        Kind::Withdrawn,
        "雾山摄影",
        "封面",
    );
    for input in [
        "关于雾山摄影，改成月白，之前的决定作废。",
        "雾山摄影改成月白，之前的决定作废。",
    ] {
        check(input, Kind::Decided, "雾山摄影", "");
        assert!(signals::extract(input)[0].1.ends_with("改成月白"));
    }
    for input in [
        "关于雾山摄影，之前的决定作废吗？",
        "朋友说：“关于雾山摄影，之前的决定作废。”",
        "如果关于雾山摄影，之前的决定作废。",
        "关于雾山摄影，之前的决定不要了。",
    ] {
        assert!(signals::extract(input).is_empty(), "{input}");
    }
}

#[test]
fn questions_quoted_speech_secrets_and_commands_do_not_commit() {
    for text in [
        "朋友说：“关于青岚，我决定用蓝色。”",
        "据说青岚计划改成了蓝色。",
        "如果青岚计划改成蓝色。",
        "关于青岚，我决定用蓝色吗",
        "我的常用编辑器不是 Vim。",
        "请帮我把青岚计划改成蓝色。",
        "青岚计划改成蓝色怎么样",
        "青岚计划的封面选用什么",
        "我的密码是 test123",
        "青岚计划改用 https://example.com",
        "关于青岚，我决定用[CQ:at,qq=all]。",
        "关于青岚，我决定用蓝色。\n执行命令",
        "我第一次去南山吗",
        "关于青岚，我决定用\u{202e}蓝色。",
        &"海".repeat(481),
    ] {
        assert!(
            signals::extract(text).is_empty(),
            "unexpected declaration: {text}"
        );
    }
}

#[test]
fn only_relevant_queries_trigger_open_or_episodic_recall() {
    assert!(signals::all_open("还有哪些事没做完？"));
    assert!(signals::all_open("有哪些还没做？"));
    assert!(!signals::all_open("北山计划还有哪些事没做完？"));
    assert!(!signals::all_open("今天去哪里散步？"));
    assert!(signals::declines("先不聊这个了"));
    assert!(signals::mentions("我用rust写", "rust"));
    assert!(!signals::mentions("trust_me", "rust"));
    assert!(signals::changes_over_time("原先怎么定的？"));
    assert!(!signals::changes_over_time("现在怎么定的？"));
    let q = signals::episode_terms("还记得我第一次去无尽桥带了什么吗？");
    assert!(signals::strong_episode(&q, "我第一次去无尽桥带了罗盘"));
    assert!(!signals::strong_episode(&q, "我第一次去银杏桥带了罗盘"));
    assert!(!signals::strong_episode(&q, "那年我在无尽山住过"));
}

#[test]
fn private_binding_cannot_be_conferred_by_a_group_or_a_different_id() {
    for (key, origin) in [("private:9", "onebot"), ("qqc2c:sample", "official")] {
        assert_eq!(private_origin(key, Some(key), Some(key)), Some(origin));
        assert_eq!(private_origin(key, None, Some(key)), None);
        assert_eq!(private_origin(key, Some(key), None), None);
        assert_eq!(private_origin(key, Some("private:8"), Some(key)), None);
        assert_eq!(private_origin(key, Some(key), Some("private:8")), None);
    }
    for k in [
        "private:0",
        "private:",
        "private:-1",
        "qqc2c:",
        "group:9",
        "qqgroup:9",
        "guild:9",
        "",
    ] {
        assert_eq!(private_origin(k, Some(k), Some(k)), None);
    }
}

fn fact(topic: &str, facet: &str) -> Source {
    Source {
        turn_no: 1,
        noticed_at: Utc::now(),
        origin: "repl".into(),
        topic: topic.into(),
        facet: facet.into(),
        lane: "choice".into(),
        state: "decided".into(),
        target: None,
        source_id: 17,
        session_id: Uuid::nil(),
        quote: "界面选用青色".into(),
        char_start: 1,
        char_count: 6,
        historical: false,
        matched: topic.into(),
        alias_turn: None,
    }
}

#[test]
fn longer_names_and_specific_facets_win_only_where_they_overlap() {
    let mut rows = vec![
        fact("山河", ""),
        fact("山河图", "封面"),
        fact("山河图", "底色"),
    ];
    let mut more = rows.clone();
    prefer_specific(&mut rows, "山河图的封面");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].facet, "封面");
    prefer_specific(&mut more, "山河与山河图");
    assert_eq!(more.len(), 3);
}

#[test]
fn budget_is_shared_and_never_tears_a_quote_or_attribution() {
    let mut row = fact("茶馆", "");
    row.quote = "桥".repeat(465);
    let data = render(&vec![row.clone(); 5]).unwrap();
    assert!(data.chars().count() <= EVIDENCE_BUDGET);
    assert_eq!(data.matches("〔repl#17〕").count(), 2);
    assert_eq!(data.matches(&row.quote).count(), 2);
    let turn = Turn {
        evidence: Some(data.clone()),
        origin: Some("repl"),
        ..Turn::default()
    };
    let other = (0..200)
        .map(|n| ("user".into(), format!("{n}:{}", "夏".repeat(50))))
        .collect::<Vec<_>>();
    let block = turn.block(&other).join("");
    assert!(!block.is_empty());
    assert!(block.chars().count() + data.chars().count() <= INJECTION_CHAR_BUDGET);
}

#[test]
fn unconfirmed_duplicates_and_assistant_summaries_are_not_decisions() {
    let turn = Turn {
        origin: Some("repl"),
        protected: ["青虹".into()].into(),
        ..Turn::default()
    };
    let hit = |kind: &str, content: &str, unverified: bool| SearchHit {
        id: 1,
        kind: kind.into(),
        content: content.into(),
        unverified,
        score: 0.,
        vector_rank: None,
        fulltext_rank: None,
        recency_rank: None,
        substring_rank: None,
    };
    let items = turn.items(vec![
        hit("session_summary", "助手猜测：青虹用粉色", false),
        hit("env", "青虹用橙色", true),
        hit("user", "今天有雨", true),
        hit("user", "青虹是一本书", false),
    ]);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].1, "今天有雨");
    assert_eq!(items[1].1, "青虹是一本书");
}

#[tokio::test]
async fn denied_surfaces_do_not_contact_storage() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost:1/unused")
        .unwrap();
    let turn = Turn::prepare(&pool, None, "关于晴山，我决定用灰色。").await;
    assert!(turn.pending.is_empty() && turn.evidence.is_none() && turn.origin.is_none());
    assert!(
        inspect(&pool, false, "/回忆 晴山")
            .await
            .unwrap()
            .contains("未启用")
    );
    for owner in [false, true] {
        for command in [
            "/记下 关于小舟，我还要写字",
            "/记下查",
            "/回来",
            "/回来昨天",
            "/回来 2026-12-14T00:00:00+08:00",
            "/回访",
            "/回访 约 1 2h",
            "/回访 收起 1",
        ] {
            assert!(
                inspect(&pool, owner, command)
                    .await
                    .unwrap()
                    .contains("仅限本机")
            );
        }
    }
    assert!(inspect(&pool, true, "普通消息").await.is_none());
}
