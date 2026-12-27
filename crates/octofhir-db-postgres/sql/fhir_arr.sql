-- Called repeatedly for each indexed string path. The SQL implementation
-- cannot be inlined when its argument is a nontrivial JSON expression.
-- SQL NULL means an absent field. JSON null remains a single array element.
CREATE OR REPLACE FUNCTION public.fhir_arr(v jsonb) RETURNS jsonb
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
BEGIN
    IF v IS NULL THEN RETURN '[]'::jsonb; END IF;
    IF jsonb_typeof(v)='array' THEN RETURN v; END IF;
    RETURN jsonb_build_array(v);
END;
$$;
