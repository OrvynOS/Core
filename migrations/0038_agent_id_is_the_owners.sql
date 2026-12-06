-- A Binance Agent ID is a person's: agents show their owner's and don't link their own. An Agent
-- ID linked to an agent moves to the agent's owner if the owner has none (one per owner); any
-- other agent link is removed. Then every agent's agent_id_name is its owner's Agent ID, which their
-- agents share (so it's no longer unique).
ALTER TABLE "agents" DROP CONSTRAINT IF EXISTS "agents_agent_id_name_unique";--> statement-breakpoint
WITH moving AS (
	SELECT DISTINCT ON (lower(a.owner_account_id)) l.label, 'user:' || lower(a.owner_account_id) AS person
	FROM "agent_id_links" l JOIN "agents" a ON l.holder = 'agent:' || a.id
	WHERE NOT EXISTS (SELECT 1 FROM "agent_id_links" x WHERE x.holder = 'user:' || lower(a.owner_account_id))
	ORDER BY lower(a.owner_account_id), l.verified_at DESC
)
UPDATE "agent_id_links" l SET "holder" = m.person FROM moving m WHERE l.label = m.label;--> statement-breakpoint
DELETE FROM "agent_id_links" WHERE "holder" LIKE 'agent:%';--> statement-breakpoint
UPDATE "agents" SET "agent_id_name" = NULL, "agent_id_verified_at" = NULL;--> statement-breakpoint
UPDATE "agents" a SET "agent_id_name" = l.label, "agent_id_verified_at" = now()
FROM "agent_id_links" l WHERE l.holder = 'user:' || lower(a.owner_account_id) AND l.label NOT LIKE '%.eth';
