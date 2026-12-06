-- 173: delete Feishu / Lark app registrations still carrying the retired `verify_failed` error kind, written before
-- the connection check reported a specific reason (#1120). The attempt is deleted; the user starts a new one. The
-- credential items such an attempt held are erased first, as the vault does when it destroys an item: ciphertext and
-- wrapped key overwritten with zeros and cleared, the item marked deleted, its grants revoked.
UPDATE grants
   SET revoked = CAST(strftime('%s', 'now') AS INTEGER) * 1000
 WHERE resource_type = 'vault_item'
   AND revoked IS NULL
   AND resource_id IN (
     SELECT vault_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND vault_item IS NOT NULL
     UNION
     SELECT device_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND device_item IS NOT NULL
   );

UPDATE vault_fields
   SET value_ct = zeroblob(length(value_ct))
 WHERE value_ct IS NOT NULL
   AND item_id IN (
     SELECT vault_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND vault_item IS NOT NULL
     UNION
     SELECT device_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND device_item IS NOT NULL
   );

UPDATE vault_fields
   SET value_ct = NULL,
       value_plain = NULL,
       hint = '',
       updated = CAST(strftime('%s', 'now') AS INTEGER) * 1000
 WHERE item_id IN (
     SELECT vault_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND vault_item IS NOT NULL
     UNION
     SELECT device_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND device_item IS NOT NULL
   );

UPDATE vault_items
   SET dek_wrapped = zeroblob(length(dek_wrapped))
 WHERE dek_wrapped IS NOT NULL
   AND id IN (
     SELECT vault_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND vault_item IS NOT NULL
     UNION
     SELECT device_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND device_item IS NOT NULL
   );

UPDATE vault_items
   SET dek_wrapped = NULL,
       kek_version = NULL,
       external_ref = NULL,
       status = 'deleted',
       updated = CAST(strftime('%s', 'now') AS INTEGER) * 1000
 WHERE status = 'active'
   AND id IN (
     SELECT vault_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND vault_item IS NOT NULL
     UNION
     SELECT device_item FROM chan_app_registrations WHERE error_kind = 'verify_failed' AND device_item IS NOT NULL
   );

DELETE FROM chan_app_registrations WHERE error_kind = 'verify_failed';
