-- Keep pending root cleanup independent of retained terminal lease history.
CREATE INDEX store_leases_released_request_idx ON store_leases (lease_id)
    WHERE owner_kind = 'request' AND state = 'released';
