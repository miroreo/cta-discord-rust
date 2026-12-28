-- Daily on-time reports are opt-in. The previous migration copied every server that had service
-- alerts on into every agency's report channel; undo that so servers choose in /subscribe.
-- (Service alerts are untouched: they stay on guilds.alert_channel / guilds.has_alerts.)
-- This runs in the same startup as that migration on a server upgrading from before the reports
-- existed, so it only ever removes the automatic enrollment, never a choice someone made.
DELETE FROM otp_report_channels;
