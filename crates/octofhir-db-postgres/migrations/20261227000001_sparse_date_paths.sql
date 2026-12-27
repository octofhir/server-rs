-- Each date index probes multiple possible choice types and both Period
-- bounds. Avoid materializing arrays and entering the inner loop for absent
-- paths. Use the non-silent existence check so strict path errors still surface.
-- Keep both signatures and fold every match for multi-valued paths.
CREATE OR REPLACE FUNCTION public.fhir_extract_date_min(resource jsonb, paths jsonpath[])
RETURNS timestamptz LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE STRICT AS $$
DECLARE
    path jsonpath;
    matches jsonb;
    result timestamptz;
BEGIN
    FOREACH path IN ARRAY paths LOOP
        CONTINUE WHEN path IS NULL;
        CONTINUE WHEN NOT jsonb_path_exists(resource, path);
        matches := jsonb_path_query_array(resource, path);
        FOR i IN 0..jsonb_array_length(matches) - 1 LOOP
            result := least(result, public.fhir_date_bound(matches ->> i, 'min'));
        END LOOP;
    END LOOP;
    RETURN result;
END;
$$;

CREATE OR REPLACE FUNCTION public.fhir_extract_date_max(resource jsonb, paths jsonpath[])
RETURNS timestamptz LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE STRICT AS $$
DECLARE
    path jsonpath;
    matches jsonb;
    result timestamptz;
BEGIN
    FOREACH path IN ARRAY paths LOOP
        CONTINUE WHEN path IS NULL;
        CONTINUE WHEN NOT jsonb_path_exists(resource, path);
        matches := jsonb_path_query_array(resource, path);
        FOR i IN 0..jsonb_array_length(matches) - 1 LOOP
            result := greatest(result, public.fhir_date_bound(matches ->> i, 'max'));
        END LOOP;
    END LOOP;
    RETURN result;
END;
$$;
