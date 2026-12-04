-- 165: indexes for channel disconnect cleanup preview and deletion (#983).
-- Eliminates full scans across `ext_events`, `chan_messages`, `thread_dispatch_refs`, `decisions`,
-- `mems`, `mem_candidates`, `team_details`, contact/party retention tables, and deletion child tables.

-- Disconnected account space lookup (`selection::spaces(Account)` and `selection::leftovers`).
CREATE INDEX IF NOT EXISTS spaces_ws_account_left
    ON spaces(workspace_id, account_id)
    WHERE connection_id IS NULL AND account_id IS NOT NULL;

-- Covering/partial lookups on `ext_events` (avoids scanning large payload rows).
CREATE INDEX IF NOT EXISTS ext_events_message_refs
    ON ext_events(message_id, work_item_id, decision_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ext_events_decision
    ON ext_events(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ext_events_actor_space
    ON ext_events(actor_party_id, space_id)
    WHERE actor_party_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ext_events_space
    ON ext_events(space_id)
    WHERE space_id IS NOT NULL;

-- Channel message reference lookups for cleanup preview, contact retention, and deletion.
CREATE INDEX IF NOT EXISTS chan_messages_decision
    ON chan_messages(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS chan_messages_sender_party_space
    ON chan_messages(sender_party_id, space_id)
    WHERE sender_party_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS chan_messages_sender_account
    ON chan_messages(sender_account_id)
    WHERE sender_account_id IS NOT NULL;

-- Standalone decision subject candidates (`selection::removable_decisions`).
CREATE INDEX IF NOT EXISTS decisions_standalone_subject
    ON decisions(workspace_id, subject_type, subject_id)
    WHERE item_id IS NULL AND session_id IS NULL;

-- Thread dispatch reply/origin reference lookups (`selection::messages_for_spaces`).
CREATE INDEX IF NOT EXISTS thread_dispatch_refs_origin
    ON thread_dispatch_refs(origin_message_id);

CREATE INDEX IF NOT EXISTS thread_dispatch_refs_reply
    ON thread_dispatch_refs(reply_message_id)
    WHERE reply_message_id IS NOT NULL;

-- Memory, team, and candidate reference lookups.
CREATE INDEX IF NOT EXISTS mems_source
    ON mems(source_type, source_id)
    WHERE source_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS mems_decision
    ON mems(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS mem_candidates_origin
    ON mem_candidates(origin, origin_id);

CREATE INDEX IF NOT EXISTS team_details_space
    ON team_details(space_id)
    WHERE space_id IS NOT NULL;

-- Sparse decision foreign/back-reference lookups (`selection::removable_decisions`).
CREATE INDEX IF NOT EXISTS flow_waits_decision
    ON flow_waits(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS grants_decision
    ON grants(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS secret_uses_decision
    ON secret_uses(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS attr_values_decision
    ON attr_values(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS merge_proposals_decision
    ON merge_proposals(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS stewards_decision
    ON stewards(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS mail_drafts_decision
    ON mail_drafts(decision_id)
    WHERE decision_id IS NOT NULL;

-- Contact retention and FK delete lookups (`selection::contacts`, `account_ids_for_parties`, `cleanup::delete`).
CREATE INDEX IF NOT EXISTS accounts_party_id
    ON accounts(party_id);

CREATE INDEX IF NOT EXISTS space_members_account_id
    ON space_members(account_id);

CREATE INDEX IF NOT EXISTS changesets_target_status
    ON changesets(target_id, status)
    WHERE target_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS merges_from
    ON merges(from_id);

CREATE INDEX IF NOT EXISTS merges_into
    ON merges(into_id);

CREATE INDEX IF NOT EXISTS merge_proposals_from
    ON merge_proposals(from_id);

CREATE INDEX IF NOT EXISTS merge_proposals_into
    ON merge_proposals(into_id);

-- Cleanup deletion child-table lookups (`cleanup::delete`).
CREATE INDEX IF NOT EXISTS output_deliveries_space
    ON output_deliveries(space_id);

CREATE INDEX IF NOT EXISTS output_deliveries_reply_msg
    ON output_deliveries(reply_message_id)
    WHERE reply_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS output_channel_preferences_party
    ON output_channel_preferences(party_id);

CREATE INDEX IF NOT EXISTS output_channel_preferences_manual_space
    ON output_channel_preferences(manual_space_id)
    WHERE manual_space_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS output_channel_preferences_learned_space
    ON output_channel_preferences(learned_space_id)
    WHERE learned_space_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS persona_bindings_space
    ON persona_bindings(space_id);

CREATE INDEX IF NOT EXISTS digest_entries_event
    ON digest_entries(event_id)
    WHERE event_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS signal_corrections_event
    ON signal_corrections(event_id);

CREATE INDEX IF NOT EXISTS thread_reply_receipts_origin
    ON thread_reply_receipts(origin_message_id);

CREATE INDEX IF NOT EXISTS thread_reply_tasks_origin_msg
    ON thread_reply_tasks(origin_message_id);

CREATE INDEX IF NOT EXISTS thread_delivery_refs_origin_msg
    ON thread_delivery_refs(origin_message_id);

-- Child-table FK indexes for `DELETE FROM parties / accounts / chan_messages / spaces` (`cleanup::delete`).
CREATE INDEX IF NOT EXISTS attr_values_party_id
    ON attr_values(party_id);

CREATE INDEX IF NOT EXISTS chan_message_reactions_actor
    ON chan_message_reactions(actor_account_id);

CREATE INDEX IF NOT EXISTS chan_trigger_receipts_sender_party
    ON chan_trigger_receipts(sender_party_id)
    WHERE sender_party_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS chan_trigger_receipts_sender_account
    ON chan_trigger_receipts(sender_account_id)
    WHERE sender_account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS channel_proactive_outbox_delivered_msg
    ON channel_proactive_outbox(delivered_message_id)
    WHERE delivered_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS channel_proactive_outbox_reply_msg
    ON channel_proactive_outbox(reply_to_message_id)
    WHERE reply_to_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS channel_proactive_outbox_space
    ON channel_proactive_outbox(space_id);

CREATE INDEX IF NOT EXISTS connections_org_party
    ON connections(org_party_id)
    WHERE org_party_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS connector_refs_account
    ON connector_refs(account_id);

CREATE INDEX IF NOT EXISTS conversation_preferences_space
    ON conversation_preferences(space_id);

CREATE INDEX IF NOT EXISTS org_domains_org
    ON org_domains(org_id);

CREATE INDEX IF NOT EXISTS persona_bindings_account
    ON persona_bindings(account_id);

CREATE INDEX IF NOT EXISTS stewards_person_id
    ON stewards(person_id);

CREATE INDEX IF NOT EXISTS task_channel_bindings_status_msg
    ON task_channel_bindings(status_message_id)
    WHERE status_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS task_channel_bindings_root_msg
    ON task_channel_bindings(root_message_id)
    WHERE root_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS task_channel_bindings_space
    ON task_channel_bindings(space_id);

CREATE INDEX IF NOT EXISTS team_details_org
    ON team_details(org_id)
    WHERE org_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS team_details_parent
    ON team_details(parent_id)
    WHERE parent_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS team_members_contact_id
    ON team_members(contact_id);

CREATE INDEX IF NOT EXISTS vault_items_account
    ON vault_items(account_id)
    WHERE account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS thread_reply_commits_receipt
    ON thread_reply_commits(receipt_id);
