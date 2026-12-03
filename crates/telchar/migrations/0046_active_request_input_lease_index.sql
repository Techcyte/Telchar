-- Abandoned detached requests probe for retained inputs by owner. Keep these
-- probes independent of historical lease count and the global active-path index.
CREATE INDEX store_leases_active_request_inputs_idx ON store_leases (owner_id)
    WHERE owner_kind = 'request' AND state = 'active' AND purpose IN ('derivation', 'input');
