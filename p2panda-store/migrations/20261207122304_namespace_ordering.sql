-- SPDX-License-Identifier: MIT OR Apache-2.0

-- Re-create orderer tables with namespaces. Existing orderer state is dropped.
-- This is fine since orderers haven't been used before v0.8.0.

DROP TABLE IF EXISTS orderer_ready_v1;
DROP TABLE IF EXISTS orderer_pending_v1;

CREATE TABLE orderer_ready_v1 (
    namespace               TEXT            NOT NULL,
    id                      TEXT            NOT NULL,
    queue_index             INTEGER         NOT NULL,
    in_queue                BOOLEAN         NOT NULL    DEFAULT TRUE,

    PRIMARY KEY (namespace, id)
);

CREATE UNIQUE INDEX ux_orderer_ready_v1 ON orderer_ready_v1 (
    namespace,
    queue_index
);

CREATE TABLE orderer_pending_v1 (
    namespace              TEXT            NOT NULL,
    id                     TEXT            NOT NULL,
    child_id               TEXT            NOT NULL,
    parent_id              TEXT            NOT NULL,
    set_digest             TEXT            NOT NULL
);

CREATE UNIQUE INDEX ux_orderer_pending_v1 ON orderer_pending_v1 (
    namespace,
    id,
    child_id,
    parent_id,
    set_digest
);

CREATE INDEX ix_orderer_pending_id_v1 ON orderer_pending_v1 (
    namespace,
    id
);

CREATE INDEX ix_orderer_pending_child_id_set_digest_v1 ON orderer_pending_v1 (
    namespace,
    child_id,
    set_digest
);
