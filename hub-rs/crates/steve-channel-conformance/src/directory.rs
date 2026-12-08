//! Group `T-Directory`: plugin-side tenant self-classification invariants, multi-account
//! identity key sanity, and bounded, deterministic, resumable organization directory sync
//! (`directory.*` RPCs).

use std::collections::HashSet;

use steve_channel_api::{
    CapabilityGapReason, ChannelDriver, ChannelErrorCode, ChannelHello, DepartmentId,
    DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectorySearchReq,
    MAX_DIRECT_REPORTS_SEED, MAX_DIRECTORY_PAGE_LIMIT, MAX_DIRECTORY_PAGES_PER_ROUND,
    MAX_REPORTING_CHAIN_HOPS, PrincipalId, SyncCursor, TenantKind, is_valid_code_id,
    is_valid_opaque_id,
};

use crate::{CaseReport, ConformanceConfig, SkipReason, SuiteGroup};

pub async fn run(
    driver: &dyn ChannelDriver,
    hello: &ChannelHello,
    cfg: &ConformanceConfig,
) -> Vec<CaseReport> {
    let mut out = Vec::new();
    let g = SuiteGroup::TDirectory;

    // 1. Mandatory tenant classification & multi-account identity quadruple invariants.
    let mut tenant_issues = Vec::new();
    if let Err(err) = hello.tenant.validate() {
        tenant_issues.push(format!("tenant.validate() failed: {err}"));
    }
    if hello.tenant.kind == TenantKind::Personal {
        if hello.tenant.name.is_some() {
            tenant_issues.push("personal tenant must not declare tenant.name".to_owned());
        }
        if !hello.tenant.verified_domains.is_empty() {
            tenant_issues
                .push("personal tenant must not declare tenant.verified_domains".to_owned());
        }
        if hello.self_org_profile.is_some() {
            tenant_issues.push("personal tenant must not declare self_org_profile".to_owned());
        }
    }
    let dir_spec = hello.capabilities.directory.spec();

    // Enforce capability-gated `work_location` honesty on `hello.self_org_profile`.
    if let Some(org) = &hello.self_org_profile {
        if hello.tenant.kind != TenantKind::Enterprise {
            tenant_issues.push("self_org_profile only valid for enterprise tenant".to_owned());
        }
        if let Err(err) = org.validate() {
            tenant_issues.push(format!("self_org_profile invalid: {err}"));
        }
        if !dir_spec.is_some_and(|d| d.provides_work_location) && org.work_location.is_some() {
            tenant_issues.push(
                "self_org_profile.work_location must be empty when directory.provides_work_location is false"
                    .to_owned(),
            );
        }
    }
    let (plugin_id, _mode, realm, self_id) = hello.account_identity_key();
    if !is_valid_code_id(plugin_id.as_str())
        || !is_valid_code_id(realm.as_str())
        || !is_valid_opaque_id(self_id.as_str())
    {
        tenant_issues.push("account_identity_key contains invalid identifier".to_owned());
    }
    if tenant_issues.is_empty() {
        out.push(CaseReport::pass(g, "tenant_classification_and_account_key"));
    } else {
        out.push(CaseReport::fail(
            g,
            "tenant_classification_and_account_key",
            tenant_issues.join("; "),
        ));
    }

    let dir_gap = || {
        hello
            .capabilities
            .directory
            .gap_reason()
            .cloned()
            .unwrap_or(CapabilityGapReason::PlatformUnsupported)
    };

    // 2. `directory.self_context`: bounded upward manager chain (loop-free), bounded direct
    //    reports, valid org profiles, and matching tenant classification.
    if !dir_spec.is_some_and(|d| d.supports_self_context) {
        out.push(CaseReport::skip(
            g,
            "directory_self_context_bounded",
            SkipReason::CapabilityUnavailable(dir_gap()),
        ));
    } else {
        match driver.directory_self_context().await {
            Ok(ctx) => {
                let mut errs = Vec::new();
                if let Err(e) = ctx.tenant.validate() {
                    errs.push(format!("ctx.tenant invalid: {e}"));
                }
                if ctx.tenant.kind != hello.tenant.kind {
                    errs.push(format!(
                        "ctx.tenant.kind ({:?}) != hello.tenant.kind ({:?})",
                        ctx.tenant.kind, hello.tenant.kind
                    ));
                }
                if let Err(e) = ctx.self_profile.validate() {
                    errs.push(format!("ctx.self_profile invalid: {e}"));
                }
                if !dir_spec.is_some_and(|d| d.provides_work_location)
                    && ctx.self_profile.work_location.is_some()
                {
                    errs.push(
                        "ctx.self_profile.work_location must be empty when directory.provides_work_location is false"
                            .to_owned(),
                    );
                }
                if ctx.manager_chain.len() > MAX_REPORTING_CHAIN_HOPS {
                    errs.push(format!(
                        "manager_chain len {} exceeds MAX_REPORTING_CHAIN_HOPS ({})",
                        ctx.manager_chain.len(),
                        MAX_REPORTING_CHAIN_HOPS
                    ));
                }
                if ctx.direct_reports.len() > MAX_DIRECT_REPORTS_SEED {
                    errs.push(format!(
                        "direct_reports len {} exceeds MAX_DIRECT_REPORTS_SEED ({})",
                        ctx.direct_reports.len(),
                        MAX_DIRECT_REPORTS_SEED
                    ));
                }
                let mut seen_mgrs = HashSet::new();
                for mgr in &ctx.manager_chain {
                    if let Err(e) = mgr.validate() {
                        errs.push(format!("manager record invalid: {e}"));
                    }
                    if !seen_mgrs.insert(mgr.principal.id.clone()) {
                        errs.push(format!(
                            "cycle/duplicate principal {} in manager_chain",
                            mgr.principal.id
                        ));
                    }
                }
                for dr in &ctx.direct_reports {
                    if let Err(e) = dr.validate() {
                        errs.push(format!("direct report record invalid: {e}"));
                    }
                }
                if errs.is_empty() {
                    out.push(CaseReport::pass(g, "directory_self_context_bounded"));
                } else {
                    out.push(CaseReport::fail(
                        g,
                        "directory_self_context_bounded",
                        errs.join("; "),
                    ));
                }
            }
            Err(e) => out.push(CaseReport::fail(
                g,
                "directory_self_context_bounded",
                format!("directory_self_context failed: {e}"),
            )),
        }
    }

    // 3. `directory.people.lookup`: bounded batch lookup, `not_found` reporting, and over-limit
    //    `InvalidRequest` refusal.
    if !dir_spec.is_some_and(|d| d.supports_people_lookup) {
        out.push(CaseReport::skip(
            g,
            "directory_lookup_people_bounded",
            SkipReason::CapabilityUnavailable(dir_gap()),
        ));
    } else {
        let missing_id = PrincipalId::from("u_nonexistent_dir_probe_v2");
        let lookup = driver
            .directory_lookup_people(DirectoryLookupReq {
                ids: vec![
                    hello.self_principal.id.clone(),
                    cfg.peer.id.clone(),
                    missing_id.clone(),
                ],
            })
            .await;
        match lookup {
            Ok(res) => {
                let mut errs = Vec::new();
                let found_ids: HashSet<&PrincipalId> =
                    res.people.iter().map(|p| &p.principal.id).collect();
                if found_ids.contains(&missing_id) {
                    errs.push("nonexistent probe id unexpectedly returned in people[]".to_owned());
                }
                if !res.not_found.contains(&missing_id) {
                    errs.push("nonexistent probe id missing from not_found[]".to_owned());
                }
                for person in &res.people {
                    if let Err(e) = person.validate() {
                        errs.push(format!("person {} invalid: {e}", person.principal.id));
                    }
                }
                // Over-limit batch MUST fail with InvalidRequest.
                let over_cap = hello.limits.max_ids_per_call.saturating_add(1);
                let too_many: Vec<PrincipalId> = (0..over_cap)
                    .map(|i| PrincipalId::from(format!("u_over_cap_{i}")))
                    .collect();
                match driver
                    .directory_lookup_people(DirectoryLookupReq { ids: too_many })
                    .await
                {
                    Err(e) if e.code == ChannelErrorCode::InvalidRequest => {}
                    other => errs.push(format!(
                        "expected InvalidRequest for over-limit batch ({over_cap}), got {other:?}"
                    )),
                }
                if errs.is_empty() {
                    out.push(CaseReport::pass(g, "directory_lookup_people_bounded"));
                } else {
                    out.push(CaseReport::fail(
                        g,
                        "directory_lookup_people_bounded",
                        errs.join("; "),
                    ));
                }
            }
            Err(e) => out.push(CaseReport::fail(
                g,
                "directory_lookup_people_bounded",
                format!("directory_lookup_people failed: {e}"),
            )),
        }
    }

    // 4. `directory.departments.list` & `directory.department_members.list`: deterministic
    //    resumable cursor pagination with zero duplicate items across pages.
    if !dir_spec.is_some_and(|d| d.supports_department_list) {
        out.push(CaseReport::skip(
            g,
            "directory_departments_and_members_resumable",
            SkipReason::CapabilityUnavailable(dir_gap()),
        ));
    } else {
        let mut errs = Vec::new();
        let mut seen_depts: HashSet<DepartmentId> = HashSet::new();
        let mut first_dept: Option<DepartmentId> = None;
        let mut cursor: Option<SyncCursor> = None;
        for page_idx in 0..MAX_DIRECTORY_PAGES_PER_ROUND {
            match driver
                .directory_list_departments(DepartmentListReq {
                    parent_id: None,
                    cursor: cursor.clone(),
                    limit: 1,
                })
                .await
            {
                Ok(page) => {
                    if page.departments.len() > 1 {
                        errs.push(format!(
                            "departments page {page_idx} returned {} items for limit=1",
                            page.departments.len()
                        ));
                    }
                    for d in &page.departments {
                        if let Err(e) = d.validate() {
                            errs.push(format!("invalid department {:?}: {e}", d.id));
                        }
                        if first_dept.is_none() {
                            first_dept = Some(d.id.clone());
                        }
                        if !seen_depts.insert(d.id.clone()) {
                            errs.push(format!(
                                "duplicate department {} across paginated pages",
                                d.id
                            ));
                        }
                    }
                    if !page.has_more && page.next_cursor.is_some() {
                        errs.push(
                            "department page has_more=false still carried next_cursor".into(),
                        );
                        break;
                    }
                    if !page.has_more {
                        break;
                    }
                    match page.next_cursor {
                        Some(next) => {
                            if cursor.as_ref() == Some(&next) {
                                errs.push("department cursor did not advance".into());
                                break;
                            }
                            cursor = Some(next);
                        }
                        None => {
                            errs.push("department page has_more=true without next_cursor".into());
                            break;
                        }
                    }
                }
                Err(e) => {
                    errs.push(format!("directory_list_departments failed: {e}"));
                    break;
                }
            }
        }

        if let Some(dept_id) = first_dept
            && dir_spec.is_some_and(|d| d.supports_department_members)
        {
            let mut seen_members: HashSet<PrincipalId> = HashSet::new();
            let mut mcursor: Option<SyncCursor> = None;
            for page_idx in 0..MAX_DIRECTORY_PAGES_PER_ROUND {
                match driver
                    .directory_list_department_members(DepartmentMembersReq {
                        department_id: dept_id.clone(),
                        cursor: mcursor.clone(),
                        limit: 1,
                    })
                    .await
                {
                    Ok(page) => {
                        if page.people.len() > 1 {
                            errs.push(format!(
                                "dept members page {page_idx} returned {} items for limit=1",
                                page.people.len()
                            ));
                        }
                        for p in &page.people {
                            if let Err(e) = p.validate() {
                                errs.push(format!("dept member invalid: {e}"));
                            }
                            if !seen_members.insert(p.principal.id.clone()) {
                                errs.push(format!(
                                    "duplicate member {} across dept member pages",
                                    p.principal.id
                                ));
                            }
                        }
                        if !page.has_more && page.next_cursor.is_some() {
                            errs.push(
                                "department members page has_more=false still carried next_cursor"
                                    .into(),
                            );
                            break;
                        }
                        if !page.has_more {
                            break;
                        }
                        match page.next_cursor {
                            Some(next) => {
                                if mcursor.as_ref() == Some(&next) {
                                    errs.push("department members cursor did not advance".into());
                                    break;
                                }
                                mcursor = Some(next);
                            }
                            None => {
                                errs.push(
                                    "department members page has_more=true without next_cursor"
                                        .into(),
                                );
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        errs.push(format!("directory_list_department_members failed: {e}"));
                        break;
                    }
                }
            }
        }

        if errs.is_empty() {
            out.push(CaseReport::pass(
                g,
                "directory_departments_and_members_resumable",
            ));
        } else {
            out.push(CaseReport::fail(
                g,
                "directory_departments_and_members_resumable",
                errs.join("; "),
            ));
        }
    }

    // 5. `directory.people.search`: honors page limit and validates returned org records.
    if !dir_spec.is_some_and(|d| d.supports_search) {
        out.push(CaseReport::skip(
            g,
            "directory_search_people_bounded",
            SkipReason::CapabilityUnavailable(dir_gap()),
        ));
    } else {
        let query = cfg
            .peer
            .display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("a")
            .to_owned();
        let req_limit = dir_spec.map_or(2, |d| d.max_page_limit.clamp(1, 2));
        let mut errs = Vec::new();
        match driver
            .directory_search_people(DirectorySearchReq {
                query,
                limit: req_limit,
            })
            .await
        {
            Ok(page) => {
                if page.people.len() > req_limit as usize {
                    errs.push(format!(
                        "search returned {} items exceeding limit {}",
                        page.people.len(),
                        req_limit
                    ));
                }
                for p in &page.people {
                    if let Err(e) = p.validate() {
                        errs.push(format!("search result invalid: {e}"));
                    }
                }
            }
            Err(e) => errs.push(format!("directory_search_people failed: {e}")),
        }

        let spec_cap = dir_spec.map_or(MAX_DIRECTORY_PAGE_LIMIT, |d| {
            d.max_page_limit.min(MAX_DIRECTORY_PAGE_LIMIT)
        });
        match driver
            .directory_search_people(DirectorySearchReq {
                query: "a".to_owned(),
                limit: MAX_DIRECTORY_PAGE_LIMIT.saturating_add(1),
            })
            .await
        {
            Err(e) if e.code == ChannelErrorCode::InvalidRequest => {}
            Ok(page) if page.people.len() <= spec_cap as usize => {}
            other => errs.push(format!(
                "over-ceiling search limit not rejected or clamped: {other:?}"
            )),
        }

        if errs.is_empty() {
            out.push(CaseReport::pass(g, "directory_search_people_bounded"));
        } else {
            out.push(CaseReport::fail(
                g,
                "directory_search_people_bounded",
                errs.join("; "),
            ));
        }
    }

    out
}
