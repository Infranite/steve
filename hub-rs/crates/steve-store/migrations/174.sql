-- 174: delete navigation-usage counters of the top-level routes that moved under Settings and Automation (#1120); the
-- web no longer records these keys and the Hub no longer accepts them.
DELETE FROM telemetry_daily
 WHERE metric = 'web.nav.open'
   AND label IN ('integrations', 'capabilities', 'signals', 'devices', 'accounts', 'vault', 'github');
