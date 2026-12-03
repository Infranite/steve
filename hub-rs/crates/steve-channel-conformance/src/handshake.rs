//! Group `G0`: Handshake validity, exact `protocol_version == 2`, capability honesty, and
//! multi-profile `profile.call` refusal on undeclared profiles.

use steve_channel_api::{
    CHANNEL_PROTOCOL_VERSION, ChannelDriver, ChannelError, ChannelErrorCode, ChannelHello,
    DEFAULT_HUMAN_INPUT_TIMEOUT_SECS, DeleteMessageReq, DepartmentId, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectorySearchReq, EditMessageReq, ExpandForwardReq,
    ForwardExpandRef, HumanInputOption, HumanInputQuestion, InteractionAck, InteractionId,
    MarkReadReq, MediaDownloadReq, MemberListReq, MessageContent, MessageLocator, OpenTurnReq,
    OutboundTarget, ProactiveNotifyKind, ProactiveNotifyReq, ProfileCallReq, PromptApprovalReq,
    PromptHumanInputReq, PromptRequestId, RawJson, ReactionOp, ReactionReq, ReactionValue,
    SearchReq, SemanticReaction, SpaceListReq, ThreadHistoryReq, ThreadId, TurnId, TypingReq,
    WritePolicy,
};

use crate::{CaseReport, ConformanceConfig, SuiteGroup};

fn honest_write_cap_refusal<T>(res: &Result<T, ChannelError>, policy: WritePolicy) -> bool {
    match res {
        Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported => true,
        Err(e)
            if policy == WritePolicy::Forbidden && e.code == ChannelErrorCode::WriteForbidden =>
        {
            true
        }
        _ => false,
    }
}

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::G0HandshakeHonesty;

    // 1. Exact protocol_version == 2 and full hello validation (including timestamp bounds).
    match hello.validate() {
        Ok(()) if hello.protocol_version == CHANNEL_PROTOCOL_VERSION => {
            out.push(CaseReport::pass(g, "hello_valid_and_exact_v2"));
        }
        Ok(()) => out.push(CaseReport::fail(
            g,
            "hello_valid_and_exact_v2",
            format!(
                "expected protocol_version 2, got {}",
                hello.protocol_version
            ),
        )),
        Err(err) => out.push(CaseReport::fail(
            g,
            "hello_valid_and_exact_v2",
            format!("hello.validate() failed: {err}"),
        )),
    }

    // 2. Capability honesty: every domain declared Unavailable MUST reject cleanly with
    //    `CapabilityUnsupported` before causing any side effect.
    let mut dishonesty = Vec::new();
    let dummy_loc = MessageLocator::from_source(cfg.space_id.clone(), "src_nonexistent_g0");
    let self_id = hello.self_principal.id.clone();

    if !hello.capabilities.editing.is_usable() {
        let res = driver
            .edit_message(EditMessageReq {
                idempotency_key: cfg.idem_key("g0-edit"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: dummy_loc.clone(),
                content: MessageContent::plain("probe"),
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("editing unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.deletion.is_usable() {
        let res = driver
            .delete_message(DeleteMessageReq {
                idempotency_key: cfg.idem_key("g0-del"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: dummy_loc.clone(),
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("deletion unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.reactions.is_usable() {
        let res = driver
            .mutate_reaction(ReactionReq {
                idempotency_key: cfg.idem_key("g0-react"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: dummy_loc.clone(),
                op: ReactionOp::Add,
                reaction: ReactionValue::Semantic {
                    semantic: SemanticReaction::Ack,
                },
                reaction_id: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("reactions unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.read_state.is_usable() {
        let res = driver
            .mark_read(MarkReadReq {
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                space_id: cfg.space_id.clone(),
                thread_id: None,
                up_to: dummy_loc.clone(),
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("read_state unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.interactivity.is_usable() {
        let res = driver
            .ack_interaction(
                &InteractionId::from("int_g0_probe"),
                InteractionAck::AcceptedSilent,
            )
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("interactivity unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.attachments.is_usable() {
        let res = driver
            .download_media(MediaDownloadReq {
                locator: dummy_loc.clone(),
                asset_id: "asset_g0_probe".into(),
                max_bytes: 1024,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("attachments unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello.capabilities.threads.is_usable() {
        let res = driver
            .list_thread_messages(ThreadHistoryReq {
                space_id: cfg.space_id.clone(),
                thread_id: ThreadId::from("th_g0_probe"),
                limit: 10,
                order: steve_channel_api::HistoryOrder::Asc,
                page_token: None,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("threads unavailable but list_thread_messages did not reject honestly");
        }
    }

    if !hello
        .capabilities
        .history
        .spec()
        .is_some_and(|h| h.supports_forward_expand)
    {
        let res = driver
            .expand_forward(ExpandForwardReq {
                locator: dummy_loc.clone(),
                expand_ref: ForwardExpandRef::from("fwd_g0_probe"),
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("forward_expand unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello
        .capabilities
        .history
        .spec()
        .is_some_and(|h| h.supports_platform_search)
    {
        let res = driver
            .search_messages(SearchReq {
                query: "probe".to_owned(),
                space_id: Some(cfg.space_id.clone()),
                sender: None,
                from_ms: None,
                to_ms: None,
                limit: 5,
                page_token: None,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("platform search unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_spaces)
    {
        let res = driver.list_spaces(SpaceListReq::default()).await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("list_spaces unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello
        .capabilities
        .audience
        .spec()
        .is_some_and(|a| a.can_list_members)
    {
        let res = driver
            .list_members(MemberListReq {
                space_id: cfg.space_id.clone(),
                page_token: None,
                limit: Some(10),
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push("list_members unavailable but did not return CapabilityUnsupported");
        }
    }

    if !hello
        .capabilities
        .signals
        .spec()
        .is_some_and(|s| s.can_send_typing)
    {
        let res = driver
            .send_typing(TypingReq {
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                space_id: cfg.space_id.clone(),
                thread_id: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("send_typing unavailable but did not return CapabilityUnsupported");
        }
    }

    let dir_spec = hello.capabilities.directory.spec();
    if !dir_spec.is_some_and(|d| d.supports_self_context) {
        let res = driver.directory_self_context().await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push(
                "directory.self_context unavailable but did not return CapabilityUnsupported",
            );
        }
    }
    if !dir_spec.is_some_and(|d| d.supports_people_lookup) {
        let res = driver
            .directory_lookup_people(DirectoryLookupReq {
                ids: vec![self_id.clone()],
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push(
                "directory.people.lookup unavailable but did not return CapabilityUnsupported",
            );
        }
    }
    if !dir_spec.is_some_and(|d| d.supports_department_list) {
        let res = driver
            .directory_list_departments(DepartmentListReq {
                parent_id: None,
                cursor: None,
                limit: 5,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push(
                "directory.departments.list unavailable but did not return CapabilityUnsupported",
            );
        }
    }
    if !dir_spec.is_some_and(|d| d.supports_department_members) {
        let res = driver
            .directory_list_department_members(DepartmentMembersReq {
                department_id: DepartmentId::from("dept_g0_probe"),
                cursor: None,
                limit: 5,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push(
                "directory.department_members.list unavailable but did not return CapabilityUnsupported",
            );
        }
    }
    if !dir_spec.is_some_and(|d| d.supports_search) {
        let res = driver
            .directory_search_people(DirectorySearchReq {
                query: "probe".to_owned(),
                limit: 5,
            })
            .await;
        if !matches!(res, Err(e) if e.code == ChannelErrorCode::CapabilityUnsupported) {
            dishonesty.push(
                "directory.people.search unavailable but did not return CapabilityUnsupported",
            );
        }
    }

    let lt_spec = hello.capabilities.live_turn.spec();
    let probe_requester = cfg.peer.clone();
    let probe_target = OutboundTarget::main_timeline(cfg.space_id.clone());
    if !lt_spec.is_some_and(|l| l.supports_streaming_updates) {
        let res = driver
            .open_turn(OpenTurnReq {
                turn_id: TurnId::new("turn_g0_probe"),
                idempotency_key: cfg.idem_key("g0-turn-open"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: probe_target.clone(),
                requester: probe_requester.clone(),
                can_stop: false,
                locale: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push("live_turn unavailable but turns.open did not reject honestly");
        }
    }
    if !lt_spec.is_some_and(|l| l.supports_approval_prompt) {
        let res = driver
            .prompt_approval(PromptApprovalReq {
                request_id: PromptRequestId::new("apr_g0_probe"),
                idempotency_key: cfg.idem_key("g0-apr"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                turn_id: None,
                target: probe_target.clone(),
                requester: probe_requester.clone(),
                tool_name: "probe".to_owned(),
                reason: "probe".to_owned(),
                rule_note: None,
                locale: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push(
                "live_turn approval prompt unavailable but turns.prompt_approval did not reject honestly",
            );
        }
    }
    if !lt_spec.is_some_and(|l| l.supports_human_input_form) {
        let res = driver
            .prompt_human_input(PromptHumanInputReq {
                request_id: PromptRequestId::new("ask_g0_probe"),
                idempotency_key: cfg.idem_key("g0-ask"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                turn_id: None,
                target: probe_target.clone(),
                requester: probe_requester.clone(),
                title: None,
                questions: vec![HumanInputQuestion {
                    id: "q1".to_owned(),
                    prompt: "probe".to_owned(),
                    options: vec![
                        HumanInputOption {
                            value: "a".to_owned(),
                            label: "A".to_owned(),
                            description: None,
                        },
                        HumanInputOption {
                            value: "b".to_owned(),
                            label: "B".to_owned(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                    required: true,
                }],
                timeout_secs: DEFAULT_HUMAN_INPUT_TIMEOUT_SECS,
                locale: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push(
                "live_turn human_input unavailable but turns.prompt_input did not reject honestly",
            );
        }
    }
    if !lt_spec.is_some_and(|l| l.supports_proactive_notify) {
        let res = driver
            .send_proactive_notify(ProactiveNotifyReq {
                idempotency_key: cfg.idem_key("g0-notify"),
                expected_sender: self_id.clone(),
                expected_mode: hello.account_mode,
                target: probe_target,
                kind: ProactiveNotifyKind::Completion,
                summary: "probe".to_owned(),
                mention: None,
                locale: None,
            })
            .await;
        if !honest_write_cap_refusal(&res, hello.write_policy) {
            dishonesty.push(
                "live_turn proactive_notify unavailable but turns.notify did not reject honestly",
            );
        }
    }

    if dishonesty.is_empty() {
        out.push(CaseReport::pass(
            g,
            "unavailable_capabilities_reject_honestly",
        ));
    } else {
        out.push(CaseReport::fail(
            g,
            "unavailable_capabilities_reject_honestly",
            dishonesty.join("; "),
        ));
    }

    // 3. Undeclared profile in `profile.call` MUST return `CapabilityUnsupported`.
    let undeclared_profile = driver
        .profile_call(ProfileCallReq {
            profile: "undeclared.profile.v99".to_owned(),
            method: "noop".to_owned(),
            arguments: RawJson::from_str("{}").expect("valid json"),
        })
        .await;
    match undeclared_profile {
        Err(err) if err.code == ChannelErrorCode::CapabilityUnsupported => {
            out.push(CaseReport::pass(g, "undeclared_profile_call_rejected"));
        }
        other => out.push(CaseReport::fail(
            g,
            "undeclared_profile_call_rejected",
            format!("expected CapabilityUnsupported for undeclared profile, got {other:?}"),
        )),
    }

    // 4. Deterministic account identity quadruple stability across repeated `hello` handshakes
    //    (`protocol.rs` §3.2): plugins MUST derive `(plugin_id, account_mode, realm,
    //    self_principal.id)` from stable platform identifiers (never ephemeral session/install
    //    UUIDs) so credential re-creation or plugin reinstall preserves Hub connection settings.
    match driver.hello().await {
        Ok(hello2) => {
            if let Err(err) = hello2.validate() {
                out.push(CaseReport::fail(
                    g,
                    "account_identity_key_stable_across_rehello",
                    format!("second hello.validate() failed: {err}"),
                ));
            } else if hello2.account_identity_key() != hello.account_identity_key() {
                out.push(CaseReport::fail(
                    g,
                    "account_identity_key_stable_across_rehello",
                    format!(
                        "account_identity_key drifted across hello calls: {:?} != {:?}",
                        hello.account_identity_key(),
                        hello2.account_identity_key()
                    ),
                ));
            } else if hello2.tenant.kind != hello.tenant.kind
                || hello2.tenant.tenant_key != hello.tenant.tenant_key
            {
                out.push(CaseReport::fail(
                    g,
                    "account_identity_key_stable_across_rehello",
                    format!(
                        "tenant identity drifted across hello calls: {:?} != {:?}",
                        hello.tenant, hello2.tenant
                    ),
                ));
            } else {
                out.push(CaseReport::pass(
                    g,
                    "account_identity_key_stable_across_rehello",
                ));
            }
        }
        Err(err) => out.push(CaseReport::fail(
            g,
            "account_identity_key_stable_across_rehello",
            format!("second hello() failed: {err}"),
        )),
    }

    out
}
