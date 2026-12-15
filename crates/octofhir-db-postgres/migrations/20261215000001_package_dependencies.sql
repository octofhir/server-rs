-- NULL distinguishes packages installed before manifest dependencies were recorded.
ALTER TABLE fcm.packages ADD COLUMN manifest_dependencies JSONB;
