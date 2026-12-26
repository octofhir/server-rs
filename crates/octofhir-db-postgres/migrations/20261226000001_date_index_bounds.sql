-- Keep the existing function identities and GiST expressions. Fold every match
-- directly instead of building a text[] with a lateral join, then unnesting it.
-- The two sides use different paths for Period.start and Period.end. A missing
-- side remains NULL so tstzrange keeps that side unbounded.
CREATE OR REPLACE FUNCTION public.fhir_extract_date_min(resource jsonb, paths jsonpath[])
RETURNS timestamptz LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE STRICT AS $$
DECLARE
    path jsonpath;
    matches jsonb;
    result timestamptz;
BEGIN
    FOREACH path IN ARRAY paths LOOP
        CONTINUE WHEN path IS NULL;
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
        matches := jsonb_path_query_array(resource, path);
        FOR i IN 0..jsonb_array_length(matches) - 1 LOOP
            result := greatest(result, public.fhir_date_bound(matches ->> i, 'max'));
        END LOOP;
    END LOOP;
    RETURN result;
END;
$$;
