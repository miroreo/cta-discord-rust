-- Opt-in same-day partial reports (8 AM, noon, 6 PM), per agency subscription.
ALTER TABLE otp_report_channels ADD COLUMN partial BOOLEAN NOT NULL DEFAULT false;
