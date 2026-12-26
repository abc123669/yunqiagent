-- The planner can inline the v35 CTE and repeat regexp_split_to_array
-- for every bigram. Expand the string once. Keep v35's lower/left order,
-- adjacent character pairs, whitespace rule and DISTINCT aggregation.
-- Identical keys preserve the existing GIN index without rewriting sessions.
CREATE OR REPLACE FUNCTION yq_context_terms(body text) RETURNS text[]
LANGUAGE SQL IMMUTABLE STRICT PARALLEL SAFE AS $$
 SELECT coalesce(array_agg(DISTINCT a || b), ARRAY[]::text[])
 FROM (
   SELECT ch AS a, lead(ch) OVER (ORDER BY n) AS b
   FROM unnest(string_to_array(lower(left(body,8192)),NULL))
        WITH ORDINALITY AS t(ch,n)
 ) AS pairs
 WHERE a !~ '[[:space:]]' AND b !~ '[[:space:]]'
$$;
