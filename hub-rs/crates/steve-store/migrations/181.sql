-- 181: clear the retired `verify_failed` error state on Feishu / Lark app registrations (#1120).
-- Credentials (`vault_items`, `vault_fields`) and `grants` remain intact; rows in
-- `credentials_saved` with both `error` and `error_kind` cleared are resumed automatically on
-- Hub startup by `AppRegistrationService::resume` and re-verified with the current specific
-- classification. Terminal rows are not reactivated.
UPDATE chan_app_registrations
   SET error = NULL,
       error_kind = NULL,
       updated = CAST(strftime('%s', 'now') AS INTEGER) * 1000
 WHERE error_kind = 'verify_failed';
