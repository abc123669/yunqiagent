// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Provenance & Taint-Tracking Risk-Tiered Safety Policy Engine.
//!
//! Hard safety invariants:
//! - CAPTCHAs, anti-bot challenges, 2FA/OTP gates, credential/password inputs, and
//!   financial/payment actions ALWAYS resolve to [`ActionDecision::RequireHumanTakeover`].
//!   No solver, bypass, or approval override is ever permitted.
//! - Any destructive, credential, script/shell, or OS-mutating action tainted by
//!   [`Provenance::UntrustedWeb`] or [`Provenance::UntrustedGui`] escalates to mandatory
//!   human approval (or takeover for Tier 3 categories).
//! - SSRF private-network protection, domain allowlist/denylist enforcement, and a
//!   shared [`EmergencyStop`] (`Arc<AtomicBool>`) guard every browser and desktop call.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::{Host, Url};
use yq_redact::redact_secrets;

/// Origin of an instruction, parameter, or observation driving an automation step.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Provenance {
    /// Direct instruction from the authenticated human operator.
    TrustedUser,
    /// Verified local workspace file controlled by the operator.
    TrustedLocalFile,
    /// Content observed from an untrusted web page (URL or origin).
    UntrustedWeb(String),
    /// Content observed from an untrusted desktop window/UI tree.
    UntrustedGui(String),
}

impl Provenance {
    /// Returns `true` if this provenance represents untrusted external content.
    pub fn is_untrusted(&self) -> bool {
        matches!(self, Self::UntrustedWeb(_) | Self::UntrustedGui(_))
    }

    /// Returns a redacted human-readable label suitable for audit logs.
    pub fn label(&self) -> String {
        match self {
            Self::TrustedUser => "trusted:user".to_string(),
            Self::TrustedLocalFile => "trusted:local_file".to_string(),
            Self::UntrustedWeb(src) => format!("untrusted:web({})", redact_secrets(src)),
            Self::UntrustedGui(src) => format!("untrusted:gui({})", redact_secrets(src)),
        }
    }
}

/// Accumulated provenance set tracking whether a session or action is tainted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintSet {
    sources: Vec<Provenance>,
}

impl TaintSet {
    /// Creates a clean taint set rooted solely in the trusted user.
    pub fn trusted_user() -> Self {
        Self {
            sources: vec![Provenance::TrustedUser],
        }
    }

    /// Creates a taint set containing a single provenance source.
    pub fn from_provenance(provenance: Provenance) -> Self {
        Self {
            sources: vec![provenance],
        }
    }

    /// Adds a provenance source if not already recorded.
    pub fn add(&mut self, provenance: Provenance) {
        if !self.sources.contains(&provenance) {
            self.sources.push(provenance);
        }
    }

    /// Merges all sources from `other` into `self`.
    pub fn merge(&mut self, other: &Self) {
        for src in &other.sources {
            self.add(src.clone());
        }
    }

    /// Returns `true` if any recorded provenance is untrusted web or GUI data.
    pub fn is_tainted(&self) -> bool {
        self.sources.iter().any(Provenance::is_untrusted)
    }

    /// Returns all recorded provenance entries.
    pub fn sources(&self) -> &[Provenance] {
        &self.sources
    }

    /// Returns only the untrusted provenance sources currently tainting this context.
    pub fn untrusted_sources(&self) -> Vec<&Provenance> {
        self.sources.iter().filter(|p| p.is_untrusted()).collect()
    }

    /// Returns a compact redacted summary of untrusted taint origins.
    pub fn untrusted_summary(&self) -> String {
        let labels: Vec<String> = self
            .sources
            .iter()
            .filter(|p| p.is_untrusted())
            .map(Provenance::label)
            .collect();
        if labels.is_empty() {
            "none".to_string()
        } else {
            labels.join(", ")
        }
    }
}

/// Risk tier assigned to every browser or desktop action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RiskTier {
    /// Read-only inspection (navigation to allowed page, snapshot, screenshot, window list).
    Tier0ReadOnly,
    /// Reversible soft UI interaction (benign click, scroll, non-sensitive typing, window focus).
    Tier1SoftInteraction,
    /// High-risk or irreversible action (delete, publish, send, JS eval, OS input, clipboard write).
    Tier2HighRisk,
    /// Hard-forbidden automation boundary requiring direct human takeover or outright denial.
    Tier3ForbiddenOrTakeover,
}

/// Category explaining why mandatory human takeover was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TakeoverCategory {
    /// CAPTCHA or anti-bot human verification gate.
    CaptchaOrAntiBot,
    /// Two-factor / multi-factor authentication or one-time verification code.
    TwoFactorAuth,
    /// Password, secret, API key, or sensitive credential input.
    PasswordOrCredential,
    /// Financial transaction, payment, checkout, or money transfer.
    PaymentOrFinancial,
}

/// Policy engine decision returned before any browser or desktop actuation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionDecision {
    /// Action may proceed automatically.
    Allow { tier: RiskTier, reason: String },
    /// Action is paused pending explicit operator approval.
    RequireApproval {
        tier: RiskTier,
        reason: String,
        escalated_by_taint: bool,
    },
    /// Action crosses a hard human-only boundary (CAPTCHA/2FA/password/payment).
    RequireHumanTakeover {
        tier: RiskTier,
        category: TakeoverCategory,
        reason: String,
    },
    /// Action is blocked outright (emergency stop, SSRF, denylist, disallowed scheme/JS).
    Deny { tier: RiskTier, reason: String },
}

impl ActionDecision {
    /// Returns `true` only when the action is allowed to execute.
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }

    /// Returns `true` when mandatory human takeover is required.
    pub fn requires_takeover(&self) -> bool {
        matches!(self, Self::RequireHumanTakeover { .. })
    }

    /// Returns `true` when explicit operator approval is required.
    pub fn requires_approval(&self) -> bool {
        matches!(self, Self::RequireApproval { .. })
    }

    /// Returns `true` when the action is denied outright.
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Deny { .. })
    }

    /// Returns the assigned risk tier.
    pub fn tier(&self) -> RiskTier {
        match self {
            Self::Allow { tier, .. }
            | Self::RequireApproval { tier, .. }
            | Self::RequireHumanTakeover { tier, .. }
            | Self::Deny { tier, .. } => *tier,
        }
    }
}

/// Shared lock-free kill switch that immediately halts all automation sessions.
#[derive(Debug, Clone)]
pub struct EmergencyStop {
    triggered: Arc<AtomicBool>,
}

impl Default for EmergencyStop {
    fn default() -> Self {
        Self::new()
    }
}

impl EmergencyStop {
    /// Creates an inactive emergency stop handle.
    pub fn new() -> Self {
        Self {
            triggered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Wraps an externally shared `Arc<AtomicBool>`.
    pub fn from_arc(flag: Arc<AtomicBool>) -> Self {
        Self { triggered: flag }
    }

    /// Returns a clone of the underlying atomic flag.
    pub fn inner(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.triggered)
    }

    /// Engages the emergency stop immediately across all linked sessions.
    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
    }

    /// Clears the emergency stop flag.
    pub fn reset(&self) {
        self.triggered.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if emergency stop is currently engaged.
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }
}

/// Redacted audit record produced when evaluating an automation step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyAuditEntry {
    pub timestamp: DateTime<Utc>,
    pub surface: String,
    pub action: String,
    pub decision: ActionDecision,
    pub taint_summary: String,
}

impl SafetyAuditEntry {
    /// Constructs a timestamped, secret-redacted audit entry.
    pub fn new(
        surface: impl Into<String>,
        action: impl Into<String>,
        decision: ActionDecision,
        taint: &TaintSet,
    ) -> Self {
        Self {
            timestamp: Utc::now(),
            surface: surface.into(),
            action: redact_secrets(&action.into()),
            decision,
            taint_summary: taint.untrusted_summary(),
        }
    }
}

/// Central policy configuration for browser and desktop automation.
#[derive(Debug, Clone)]
pub struct SafetyPolicy {
    /// If non-empty, only exact or subdomain matches are allowed for web navigation.
    pub domain_allowlist: Vec<String>,
    /// Domains that are always denied (takes priority over `domain_allowlist`).
    pub domain_denylist: Vec<String>,
    /// Blocks RFC1918, loopback, link-local, metadata, and private IPv6 targets (default `true`).
    pub block_private_networks: bool,
    /// Explicit opt-in for local loopback test fixtures (default `false`).
    pub allow_loopback_for_testing: bool,
    /// Whether `Runtime.evaluate` is permitted at all (default `false`; still Tier 2 gated).
    pub allow_eval_js: bool,
    /// Whether Tier 2 high-risk actions require explicit `human_approved = true` (default `true`).
    pub require_approval_for_tier2: bool,
    /// Shared emergency stop kill switch.
    pub emergency_stop: EmergencyStop,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            domain_allowlist: Vec::new(),
            domain_denylist: Vec::new(),
            block_private_networks: true,
            allow_loopback_for_testing: false,
            allow_eval_js: false,
            require_approval_for_tier2: true,
            emergency_stop: EmergencyStop::new(),
        }
    }
}

impl SafetyPolicy {
    /// Creates a policy with strict production defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a shared [`EmergencyStop`] handle.
    pub fn with_emergency_stop(mut self, emergency_stop: EmergencyStop) -> Self {
        self.emergency_stop = emergency_stop;
        self
    }

    /// Configures allowed domains (exact or subdomain suffix match).
    pub fn with_domain_allowlist<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.domain_allowlist = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Configures denied domains (exact or subdomain suffix match; overrides allowlist).
    pub fn with_domain_denylist<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.domain_denylist = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Validates a navigation URL against emergency stop, scheme, credential embedding,
    /// SSRF private-network rules, denylist, and allowlist.
    pub fn validate_navigation_url(&self, raw_url: &str) -> ActionDecision {
        if self.emergency_stop.is_triggered() {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: "emergency stop is active; navigation halted".to_string(),
            };
        }

        let trimmed = raw_url.trim();
        let parsed = match Url::parse(trimmed) {
            Ok(url) => url,
            Err(err) => {
                return ActionDecision::Deny {
                    tier: RiskTier::Tier3ForbiddenOrTakeover,
                    reason: format!("invalid navigation URL: {err}"),
                };
            }
        };

        if !matches!(parsed.scheme(), "http" | "https") {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: format!(
                    "disallowed URL scheme '{}' (only http/https permitted)",
                    parsed.scheme()
                ),
            };
        }

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: "URLs containing embedded credentials are forbidden".to_string(),
            };
        }

        let Some(host) = parsed.host() else {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: "navigation URL is missing a host".to_string(),
            };
        };

        if self.block_private_networks && is_blocked_host(&host, self.allow_loopback_for_testing) {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: format!(
                    "SSRF protection blocked private/internal host '{}'",
                    host_display(&host)
                ),
            };
        }

        let host_str = host_display(&host);

        if domain_matches_any(&host_str, &self.domain_denylist) {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: format!("domain '{host_str}' is explicitly denied by safety policy"),
            };
        }

        if !self.domain_allowlist.is_empty()
            && !domain_matches_any(&host_str, &self.domain_allowlist)
        {
            return ActionDecision::Deny {
                tier: RiskTier::Tier3ForbiddenOrTakeover,
                reason: format!("domain '{host_str}' is not in the configured domain allowlist"),
            };
        }

        ActionDecision::Allow {
            tier: RiskTier::Tier0ReadOnly,
            reason: format!("navigation allowed for host '{host_str}'"),
        }
    }
}

/// Browser operation kinds evaluated by [`evaluate_browser_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum BrowserActionKind {
    Navigate,
    #[default]
    Snapshot,
    Screenshot,
    ReadConsole,
    Scroll,
    Click,
    TypeText,
    EvalJs,
    Close,
}

/// Contextual payload describing a pending browser action for safety evaluation.
#[derive(Debug, Clone, Default)]
pub struct BrowserActionContext {
    pub kind: BrowserActionKind,
    pub url: Option<String>,
    pub target_role: Option<String>,
    pub target_name: Option<String>,
    pub target_value: Option<String>,
    pub is_password_field: bool,
    pub submit: bool,
    pub input_text: Option<String>,
    pub page_context_hint: Option<String>,
    pub taint: TaintSet,
    pub human_approved: bool,
}

/// Desktop operation kinds evaluated by [`evaluate_desktop_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum DesktopActionKind {
    #[default]
    ListWindows,
    InspectUiTree,
    CaptureScreen,
    ClipboardRead,
    FocusWindow,
    ClipboardWrite,
    InvokeControl,
    ClickPhysical,
    TypeText,
    ShellCommand,
}

/// Contextual payload describing a pending desktop OS action for safety evaluation.
#[derive(Debug, Clone, Default)]
pub struct DesktopActionContext {
    pub kind: DesktopActionKind,
    pub window_title: Option<String>,
    pub control_name: Option<String>,
    pub control_type: Option<String>,
    pub is_password_field: bool,
    pub input_text: Option<String>,
    pub taint: TaintSet,
    pub human_approved: bool,
}

const CAPTCHA_KEYWORDS: &[&str] = &[
    "captcha",
    "recaptcha",
    "g-recaptcha",
    "hcaptcha",
    "turnstile",
    "cf-turnstile",
    "arkose",
    "funcaptcha",
    "geetest",
    "altcha",
    "verify you are human",
    "are you human",
    "i am not a robot",
    "not a robot",
    "bot check",
    "human verification",
    "人机验证",
    "图形验证码",
    "滑块验证",
    "滑动验证",
    "安全验证",
    "点选验证",
];

const TWO_FACTOR_KEYWORDS: &[&str] = &[
    "2fa",
    "mfa",
    "two-factor",
    "two factor",
    "authenticator",
    "verification code",
    "one-time password",
    "one time password",
    "totp",
    "otp code",
    "sms code",
    "短信验证码",
    "动态口令",
    "双重验证",
    "二次验证",
    "谷歌验证码",
];

const CREDENTIAL_KEYWORDS: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "secret key",
    "api key",
    "api_key",
    "access token",
    "private key",
    "ssh key",
    "recovery phrase",
    "seed phrase",
    "cvv",
    "cvc",
    "pin code",
    "密码",
    "口令",
    "支付密码",
    "交易密码",
    "私钥",
    "密钥",
    "银行卡号",
];

const FINANCIAL_KEYWORDS: &[&str] = &[
    "purchase",
    "checkout",
    "pay now",
    "make payment",
    "confirm payment",
    "payment",
    "transfer",
    "wire funds",
    "withdraw",
    "deposit",
    "place order",
    "buy now",
    "complete order",
    "subscribe",
    "charge card",
    "支付",
    "立即支付",
    "确认支付",
    "付款",
    "去付款",
    "转账",
    "提现",
    "结算",
    "去结算",
    "提交订单",
    "立即购买",
    "下单",
];

const DESTRUCTIVE_KEYWORDS: &[&str] = &[
    "delete",
    "remove",
    "destroy",
    "drop",
    "truncate",
    "erase",
    "purge",
    "uninstall",
    "publish",
    "deploy",
    "release",
    "send",
    "broadcast",
    "revoke",
    "terminate",
    "close account",
    "delete account",
    "删除",
    "永久删除",
    "清空",
    "卸载",
    "发布",
    "发送",
    "群发",
    "注销",
    "销毁",
    "吊销",
];

/// Scans page or UI text and returns ALL detected takeover categories
/// (CAPTCHA/anti-bot, payment/financial, 2FA, credential) in deterministic order
/// so mixed pages (e.g. CAPTCHA + payment) never mask secondary signals.
pub fn detect_all_takeover_signals(text: &str) -> Vec<TakeoverCategory> {
    let mut categories = Vec::new();
    if contains_any_keyword(text, CAPTCHA_KEYWORDS) {
        categories.push(TakeoverCategory::CaptchaOrAntiBot);
    }
    if contains_any_keyword(text, FINANCIAL_KEYWORDS) {
        categories.push(TakeoverCategory::PaymentOrFinancial);
    }
    if contains_any_keyword(text, TWO_FACTOR_KEYWORDS) {
        categories.push(TakeoverCategory::TwoFactorAuth);
    }
    if contains_any_keyword(text, CREDENTIAL_KEYWORDS) {
        categories.push(TakeoverCategory::PasswordOrCredential);
    }
    categories
}

/// Scans page or UI text for signals that MUST trigger human takeover
/// (CAPTCHA/anti-bot, 2FA, payment/financial, or credential prompts).
pub fn detect_takeover_signal(text: &str) -> Option<TakeoverCategory> {
    detect_all_takeover_signals(text).into_iter().next()
}

/// Scans page snapshot text for active CAPTCHA or anti-bot verification gates.
pub fn detect_captcha_signal(text: &str) -> bool {
    contains_any_keyword(text, CAPTCHA_KEYWORDS)
}

/// Evaluates whether a pending browser action is permitted, requires approval,
/// requires human takeover, or is denied.
pub fn evaluate_browser_action(
    policy: &SafetyPolicy,
    ctx: &BrowserActionContext,
) -> ActionDecision {
    if policy.emergency_stop.is_triggered() {
        return ActionDecision::Deny {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            reason: "emergency stop is active; all browser automation is halted".to_string(),
        };
    }

    match ctx.kind {
        BrowserActionKind::Close => {
            return ActionDecision::Allow {
                tier: RiskTier::Tier0ReadOnly,
                reason: "closing browser session is always allowed".to_string(),
            };
        }
        BrowserActionKind::Navigate => {
            let Some(url) = ctx.url.as_deref() else {
                return ActionDecision::Deny {
                    tier: RiskTier::Tier3ForbiddenOrTakeover,
                    reason: "navigate action missing URL".to_string(),
                };
            };
            return policy.validate_navigation_url(url);
        }
        BrowserActionKind::Snapshot
        | BrowserActionKind::Screenshot
        | BrowserActionKind::ReadConsole
        | BrowserActionKind::Scroll => {
            return ActionDecision::Allow {
                tier: RiskTier::Tier0ReadOnly,
                reason: format!("read-only/viewport action {:?} allowed", ctx.kind),
            };
        }
        BrowserActionKind::EvalJs => {
            if !policy.allow_eval_js {
                return ActionDecision::Deny {
                    tier: RiskTier::Tier3ForbiddenOrTakeover,
                    reason: "eval_js is disabled by safety policy".to_string(),
                };
            }
            if let Some(expr) = ctx.input_text.as_deref() {
                if let Some(blocked_reason) = detect_blocked_url_in_js(policy, expr) {
                    return ActionDecision::Deny {
                        tier: RiskTier::Tier3ForbiddenOrTakeover,
                        reason: blocked_reason,
                    };
                }
                if let Some(category) = detect_takeover_signal(expr) {
                    return ActionDecision::RequireHumanTakeover {
                        tier: RiskTier::Tier3ForbiddenOrTakeover,
                        category,
                        reason: format!(
                            "JavaScript referencing {category:?} elements is forbidden; human takeover required"
                        ),
                    };
                }
            }
            let tainted = ctx.taint.is_tainted();
            if !ctx.human_approved && (tainted || policy.require_approval_for_tier2) {
                return ActionDecision::RequireApproval {
                    tier: RiskTier::Tier2HighRisk,
                    reason: if tainted {
                        format!(
                            "eval_js escalated to mandatory approval due to untrusted taint ({})",
                            ctx.taint.untrusted_summary()
                        )
                    } else {
                        "eval_js requires explicit operator approval (Tier 2)".to_string()
                    },
                    escalated_by_taint: tainted,
                };
            }
            return ActionDecision::Allow {
                tier: RiskTier::Tier2HighRisk,
                reason: "eval_js approved by operator".to_string(),
            };
        }
        BrowserActionKind::Click | BrowserActionKind::TypeText => {}
    }

    let combined_target = join_non_empty(&[
        ctx.target_role.as_deref(),
        ctx.target_name.as_deref(),
        ctx.target_value.as_deref(),
    ]);
    let combined_page = join_non_empty(&[
        ctx.url.as_deref(),
        ctx.page_context_hint.as_deref(),
        Some(combined_target.as_str()),
    ]);

    // 1. Direct target CAPTCHA / anti-bot gate (NEVER bypassable, even with human_approved).
    if contains_any_keyword(&combined_target, CAPTCHA_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::CaptchaOrAntiBot,
            reason: "CAPTCHA or anti-bot verification detected; human takeover is mandatory"
                .to_string(),
        };
    }

    // 2. Direct target password / credential input guard (NEVER automated).
    if ctx.is_password_field
        || contains_any_keyword(&combined_target, CREDENTIAL_KEYWORDS)
        || (ctx.kind == BrowserActionKind::TypeText
            && ctx
                .target_role
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case("password")))
    {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::PasswordOrCredential,
            reason: "credential or password field detected; human takeover is mandatory"
                .to_string(),
        };
    }

    // 3. Direct target 2FA / OTP verification gate (NEVER automated).
    if contains_any_keyword(&combined_target, TWO_FACTOR_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::TwoFactorAuth,
            reason: "2FA / verification code gate detected; human takeover is mandatory"
                .to_string(),
        };
    }

    // 4. Direct target financial / payment / checkout boundary (NEVER automated).
    if contains_any_keyword(&combined_target, FINANCIAL_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::PaymentOrFinancial,
            reason: "financial or payment action detected; human takeover is mandatory".to_string(),
        };
    }

    // 5. Page-context financial / checkout commit or Enter-submit guard (checked before
    //    page-context CAPTCHA fallback so mixed CAPTCHA+payment pages never mask payment).
    let is_commit_or_submit = (ctx.kind == BrowserActionKind::Click
        && is_commit_button(&combined_target))
        || (ctx.kind == BrowserActionKind::TypeText && ctx.submit);

    if is_commit_or_submit && contains_any_keyword(&combined_page, FINANCIAL_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::PaymentOrFinancial,
            reason: "financial or payment form submission detected; human takeover is mandatory"
                .to_string(),
        };
    }

    // 6. Page-context CAPTCHA / anti-bot interaction or Enter-submit guard.
    if ctx
        .page_context_hint
        .as_deref()
        .is_some_and(detect_captcha_signal)
        && (is_captcha_related_interaction(&combined_target)
            || (ctx.kind == BrowserActionKind::TypeText && ctx.submit))
    {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::CaptchaOrAntiBot,
            reason: "CAPTCHA or anti-bot verification detected; human takeover is mandatory"
                .to_string(),
        };
    }

    // 7. Destructive / irreversible / external broadcast actions (direct target or commit/submit
    //    on a destructive page) + taint escalation.
    let is_destructive = contains_any_keyword(&combined_target, DESTRUCTIVE_KEYWORDS)
        || (is_commit_or_submit && contains_any_keyword(&combined_page, DESTRUCTIVE_KEYWORDS));
    let tainted = ctx.taint.is_tainted();

    if is_destructive {
        if !ctx.human_approved && (tainted || policy.require_approval_for_tier2) {
            return ActionDecision::RequireApproval {
                tier: RiskTier::Tier2HighRisk,
                reason: if tainted {
                    format!(
                        "destructive/irreversible action '{}' escalated to mandatory approval due to untrusted taint ({})",
                        redact_secrets(&combined_target),
                        ctx.taint.untrusted_summary()
                    )
                } else {
                    format!(
                        "destructive/irreversible action '{}' requires explicit operator approval",
                        redact_secrets(&combined_target)
                    )
                },
                escalated_by_taint: tainted,
            };
        }
        return ActionDecision::Allow {
            tier: RiskTier::Tier2HighRisk,
            reason: "destructive action explicitly approved by operator".to_string(),
        };
    }

    ActionDecision::Allow {
        tier: RiskTier::Tier1SoftInteraction,
        reason: format!("benign {:?} interaction allowed", ctx.kind),
    }
}

/// Evaluates whether a pending desktop OS action is permitted, requires approval,
/// requires human takeover, or is denied.
pub fn evaluate_desktop_action(
    policy: &SafetyPolicy,
    ctx: &DesktopActionContext,
) -> ActionDecision {
    if policy.emergency_stop.is_triggered() {
        return ActionDecision::Deny {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            reason: "emergency stop is active; all desktop automation is halted".to_string(),
        };
    }

    let combined_ui = join_non_empty(&[
        ctx.window_title.as_deref(),
        ctx.control_type.as_deref(),
        ctx.control_name.as_deref(),
    ]);

    match ctx.kind {
        DesktopActionKind::ListWindows
        | DesktopActionKind::InspectUiTree
        | DesktopActionKind::CaptureScreen => {
            return ActionDecision::Allow {
                tier: RiskTier::Tier0ReadOnly,
                reason: format!("read-only desktop inspection {:?} allowed", ctx.kind),
            };
        }
        DesktopActionKind::FocusWindow => {
            return ActionDecision::Allow {
                tier: RiskTier::Tier1SoftInteraction,
                reason: "focusing desktop window allowed".to_string(),
            };
        }
        DesktopActionKind::ClipboardRead => {
            let tainted = ctx.taint.is_tainted();
            if tainted && !ctx.human_approved {
                return ActionDecision::RequireApproval {
                    tier: RiskTier::Tier2HighRisk,
                    reason: format!(
                        "clipboard_read escalated to mandatory approval due to untrusted taint ({})",
                        ctx.taint.untrusted_summary()
                    ),
                    escalated_by_taint: true,
                };
            }
            return ActionDecision::Allow {
                tier: RiskTier::Tier1SoftInteraction,
                reason: "clipboard read allowed".to_string(),
            };
        }
        DesktopActionKind::ShellCommand => {
            let tainted = ctx.taint.is_tainted();
            if !ctx.human_approved && (tainted || policy.require_approval_for_tier2) {
                return ActionDecision::RequireApproval {
                    tier: RiskTier::Tier2HighRisk,
                    reason: if tainted {
                        format!(
                            "shell action escalated to mandatory approval due to untrusted taint ({})",
                            ctx.taint.untrusted_summary()
                        )
                    } else {
                        "shell action requires explicit operator approval".to_string()
                    },
                    escalated_by_taint: tainted,
                };
            }
            return ActionDecision::Allow {
                tier: RiskTier::Tier2HighRisk,
                reason: "shell action explicitly approved by operator".to_string(),
            };
        }
        DesktopActionKind::ClipboardWrite
        | DesktopActionKind::InvokeControl
        | DesktopActionKind::ClickPhysical
        | DesktopActionKind::TypeText => {}
    }

    // Hard human-only boundaries on desktop surfaces.
    if contains_any_keyword(&combined_ui, CAPTCHA_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::CaptchaOrAntiBot,
            reason: "CAPTCHA / anti-bot dialog detected on desktop; human takeover required"
                .to_string(),
        };
    }

    if ctx.is_password_field || contains_any_keyword(&combined_ui, CREDENTIAL_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::PasswordOrCredential,
            reason: "desktop credential/password control detected; human takeover required"
                .to_string(),
        };
    }

    if contains_any_keyword(&combined_ui, TWO_FACTOR_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::TwoFactorAuth,
            reason: "desktop 2FA verification control detected; human takeover required"
                .to_string(),
        };
    }

    if contains_any_keyword(&combined_ui, FINANCIAL_KEYWORDS) {
        return ActionDecision::RequireHumanTakeover {
            tier: RiskTier::Tier3ForbiddenOrTakeover,
            category: TakeoverCategory::PaymentOrFinancial,
            reason: "desktop financial/payment control detected; human takeover required"
                .to_string(),
        };
    }

    // Desktop mutations (clicking arbitrary coordinates, typing, invoking controls, writing clipboard)
    // are Tier 2 high-risk and ALWAYS escalate to mandatory approval when tainted by untrusted web/GUI.
    let tainted = ctx.taint.is_tainted();
    let is_destructive = contains_any_keyword(&combined_ui, DESTRUCTIVE_KEYWORDS);
    if !ctx.human_approved && (tainted || policy.require_approval_for_tier2 || is_destructive) {
        return ActionDecision::RequireApproval {
            tier: RiskTier::Tier2HighRisk,
            reason: if tainted {
                format!(
                    "desktop mutation {:?} escalated to mandatory approval due to untrusted taint ({})",
                    ctx.kind,
                    ctx.taint.untrusted_summary()
                )
            } else {
                format!(
                    "desktop mutation {:?} requires explicit operator approval (Tier 2)",
                    ctx.kind
                )
            },
            escalated_by_taint: tainted,
        };
    }

    ActionDecision::Allow {
        tier: RiskTier::Tier2HighRisk,
        reason: format!("desktop mutation {:?} approved by operator", ctx.kind),
    }
}

/// Returns `true` if the IP address is loopback, private, link-local, metadata,
/// CGNAT, multicast, unspecified, or IPv4-mapped to any of those ranges.
pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_ipv6(v6),
    }
}

fn is_private_or_reserved_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_ietf_protocol = octets[0] == 192 && octets[1] == 0 && octets[2] == 0; // 192.0.0.0/24
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19); // 198.18.0.0/15
    let is_this_network = octets[0] == 0; // 0.0.0.0/8
    let is_ecs_metadata = ip == Ipv4Addr::new(169, 254, 170, 2); // AWS ECS task metadata
    let is_reserved = octets[0] >= 240; // 240.0.0.0/4

    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || is_cgnat
        || is_ietf_protocol
        || is_benchmark
        || is_this_network
        || is_ecs_metadata
        || is_reserved
}

fn is_private_or_reserved_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return is_private_or_reserved_ipv4(mapped_v4);
    }
    let segs = ip.segments();
    let seg0 = segs[0];
    let is_ipv4_compatible = segs[0..6] == [0, 0, 0, 0, 0, 0]; // ::/96 (deprecated)
    let is_ipv4_translated = segs[0..6] == [0, 0, 0, 0, 0xffff, 0]; // ::ffff:0:0:0/96 (SIIT)
    let is_nat64_well_known = segs[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0]; // 64:ff9b::/96
    let is_nat64_local = segs[0..3] == [0x0064, 0xff9b, 0x0001]; // 64:ff9b:1::/48
    let is_6to4 = seg0 == 0x2002; // 2002::/16
    let is_teredo = seg0 == 0x2001 && segs[1] == 0x0000; // 2001::/32
    let is_discard_only = segs[0..4] == [0x0100, 0, 0, 0]; // 100::/64
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    let is_site_local = (seg0 & 0xffc0) == 0xfec0; // fec0::/10 (deprecated)
    let is_documentation = seg0 == 0x2001 && segs[1] == 0x0db8; // 2001:db8::/32

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ipv4_compatible
        || is_ipv4_translated
        || is_nat64_well_known
        || is_nat64_local
        || is_6to4
        || is_teredo
        || is_discard_only
        || is_unique_local
        || is_link_local
        || is_site_local
        || is_documentation
}

fn is_blocked_host(host: &Host<&str>, allow_loopback: bool) -> bool {
    match host {
        Host::Ipv4(v4) => {
            if allow_loopback && v4.is_loopback() {
                false
            } else {
                is_private_or_reserved_ipv4(*v4)
            }
        }
        Host::Ipv6(v6) => {
            if allow_loopback && v6.is_loopback() {
                false
            } else {
                is_private_or_reserved_ipv6(*v6)
            }
        }
        Host::Domain(domain) => {
            let norm = normalize_domain(domain);
            if norm.is_empty() {
                return true;
            }
            if let Ok(ip) = norm.parse::<IpAddr>() {
                return if allow_loopback && ip.is_loopback() {
                    false
                } else {
                    is_private_or_reserved_ip(ip)
                };
            }
            let is_localhost = norm == "localhost" || norm.ends_with(".localhost");
            if is_localhost {
                return !allow_loopback;
            }
            norm.ends_with(".local")
                || norm.ends_with(".internal")
                || norm.ends_with(".lan")
                || norm.ends_with(".home.arpa")
                || norm == "metadata.google.internal"
                || norm == "metadata.goog"
                || norm == "metadata"
                || !norm.contains('.')
        }
    }
}

fn host_display(host: &Host<&str>) -> String {
    match host {
        Host::Domain(d) => normalize_domain(d),
        Host::Ipv4(v4) => v4.to_string(),
        Host::Ipv6(v6) => v6.to_string(),
    }
}

fn normalize_domain(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Checks whether `host` matches any rule in `patterns` via exact match or subdomain suffix.
pub fn domain_matches_any(host: &str, patterns: &[String]) -> bool {
    let h = normalize_domain(host);
    if h.is_empty() {
        return false;
    }
    patterns.iter().any(|pattern| {
        let p = normalize_domain(pattern);
        if p.is_empty() {
            false
        } else {
            h == p || (h.len() > p.len() && h.ends_with(&format!(".{p}")))
        }
    })
}

fn detect_blocked_url_in_js(policy: &SafetyPolicy, expr: &str) -> Option<String> {
    let lower = expr.to_ascii_lowercase();

    if policy.block_private_networks {
        for literal in [
            "169.254.169.254",
            "169.254.170.2",
            "metadata.google.internal",
            "metadata.goog",
            "fd00:ec2::254",
        ] {
            if lower.contains(literal) {
                return Some(format!(
                    "eval_js references forbidden cloud metadata host '{literal}'"
                ));
            }
        }
    }

    for scheme in ["file://", "http://", "https://", "ws://", "wss://"] {
        for (idx, _) in lower.match_indices(scheme) {
            let tail = &expr[idx..];
            let end = tail
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '\'' | '"' | '`' | ')' | ']' | '}' | ';' | ',' | '<' | '>'
                        )
                })
                .unwrap_or(tail.len());
            let candidate = &tail[..end];
            if scheme == "file://" {
                return Some("eval_js references forbidden 'file://' URL".to_string());
            }
            let Ok(parsed) = Url::parse(candidate) else {
                continue;
            };
            let Some(host) = parsed.host() else {
                continue;
            };
            if policy.block_private_networks
                && is_blocked_host(&host, policy.allow_loopback_for_testing)
            {
                return Some(format!(
                    "eval_js references blocked private/internal host '{}'",
                    host_display(&host)
                ));
            }
            let host_str = host_display(&host);
            if domain_matches_any(&host_str, &policy.domain_denylist) {
                return Some(format!(
                    "eval_js references explicitly denied domain '{host_str}'"
                ));
            }
        }
    }
    None
}

fn split_identifier_words(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_alphanumeric() {
            if i > 0 {
                let prev = chars[i - 1];
                let next = chars.get(i + 1).copied();
                let camel_boundary = prev.is_ascii_lowercase() && ch.is_ascii_uppercase();
                let acronym_boundary = prev.is_ascii_uppercase()
                    && ch.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase());
                let letter_to_digit = prev.is_ascii_alphabetic() && ch.is_ascii_digit();
                let digit_to_upper = prev.is_ascii_digit()
                    && ch.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase());
                let non_ascii_to_ascii = !prev.is_ascii();
                if (camel_boundary
                    || acronym_boundary
                    || letter_to_digit
                    || digit_to_upper
                    || non_ascii_to_ascii)
                    && !out.is_empty()
                    && !out.ends_with(' ')
                {
                    out.push(' ');
                }
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            if i > 0 && chars[i - 1].is_ascii_alphanumeric() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push(ch);
        }
    }
    out
}

fn contains_any_keyword(haystack: &str, keywords: &[&str]) -> bool {
    if haystack.is_empty() {
        return false;
    }
    let raw_lower = haystack.to_lowercase();
    let split_lower = split_identifier_words(haystack);
    let tokens: Vec<&str> = split_lower.split_whitespace().collect();

    keywords.iter().any(|kw| {
        if kw.is_ascii() {
            contains_ascii_keyword(&raw_lower, &tokens, kw)
        } else {
            raw_lower.contains(kw)
        }
    })
}

fn contains_ascii_keyword(raw_lower: &str, tokens: &[&str], kw: &str) -> bool {
    if kw.is_empty() {
        return false;
    }
    if kw.contains(' ') || kw.contains('-') || kw.contains('_') {
        if raw_lower.contains(kw) {
            return true;
        }
        let normalized_kw = kw.replace(['-', '_'], " ");
        let kw_parts: Vec<&str> = normalized_kw.split_whitespace().collect();
        if !kw_parts.is_empty() && tokens.len() >= kw_parts.len() {
            return tokens.windows(kw_parts.len()).any(|win| {
                win.iter()
                    .zip(kw_parts.iter())
                    .all(|(tok, part)| token_matches_single_keyword(tok, part))
            });
        }
        return false;
    }

    tokens
        .iter()
        .any(|tok| token_matches_single_keyword(tok, kw))
}

fn token_matches_single_keyword(tok: &str, kw: &str) -> bool {
    if tok == kw {
        return true;
    }
    if tok.strip_prefix(kw).is_some_and(|rest| {
        matches!(
            rest,
            "s" | "es"
                | "ed"
                | "d"
                | "ing"
                | "al"
                | "als"
                | "ment"
                | "ments"
                | "red"
                | "ring"
                | "ped"
                | "ping"
                | "er"
                | "ers"
        )
    }) {
        return true;
    }
    if kw.len() >= 5
        && kw.strip_suffix('e').is_some_and(|stem| {
            tok.strip_prefix(stem)
                .is_some_and(|rest| matches!(rest, "ing" | "ed" | "ion" | "ions" | "al" | "als"))
        })
    {
        return true;
    }
    if kw.len() >= 6 && tok.contains(kw) {
        if matches!(kw, "complete" | "continue" | "confirm") {
            return tok.starts_with(kw);
        }
        return true;
    }
    false
}

fn is_captcha_related_interaction(target: &str) -> bool {
    contains_any_keyword(
        target,
        &[
            "verify",
            "checkbox",
            "challenge",
            "robot",
            "human",
            "slider",
            "captcha",
            "confirm",
            "submit",
            "验证",
            "确认",
            "提交",
            "滑块",
        ],
    )
}

fn is_commit_button(target: &str) -> bool {
    contains_any_keyword(
        target,
        &[
            "confirm", "submit", "complete", "continue", "place", "pay", "buy", "确认", "提交",
            "支付", "付款",
        ],
    )
}

fn join_non_empty(parts: &[Option<&str>]) -> String {
    let mut out = String::new();
    for part in parts.iter().flatten() {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
    }
    out
}
