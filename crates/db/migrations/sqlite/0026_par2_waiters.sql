-- The PAR2 repair a parked import waits for. Settling that repair ends the wait.
ALTER TABLE queue ADD COLUMN waiting_par2_job BLOB;
