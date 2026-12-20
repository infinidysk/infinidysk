-- A verified pointer that another instance's download claim kept out of arr_owners.
-- Protect the item until this path is adopted or retargeted, or unlinked cleanup removes it.
CREATE TABLE arr_link_holds (
    instance_id UUID NOT NULL,
    path TEXT NOT NULL,
    item_id UUID NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    PRIMARY KEY (instance_id, path)
);
CREATE INDEX arr_link_holds_item ON arr_link_holds (item_id);
