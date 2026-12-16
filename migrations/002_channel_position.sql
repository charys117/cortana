-- Port of alembic revision 002: Discord sidebar ordering. NULL for threads.
ALTER TABLE channels ADD COLUMN position integer;
