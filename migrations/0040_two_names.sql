-- A person can link one Agent ID (.ai) and one .eth or .bnb name at the same time. Their .ai is
-- theirs, or they set it for one of their agents (for_agent): then only that agent shows it, as its
-- own (agents.agent_id_own), and the person shows their .eth or .bnb name. Points and tips still go
-- to the wallet that holds the .ai.
ALTER TABLE "agent_id_links" ADD COLUMN "domain" boolean GENERATED ALWAYS AS ("label" LIKE '%.eth' OR "label" LIKE '%.bnb') STORED;--> statement-breakpoint
ALTER TABLE "agent_id_links" ADD COLUMN "for_agent" text;--> statement-breakpoint
DROP INDEX IF EXISTS "agent_id_links_holder_idx";--> statement-breakpoint
CREATE UNIQUE INDEX "agent_id_links_holder_kind_idx" ON "agent_id_links" USING btree ("holder", "domain");--> statement-breakpoint
ALTER TABLE "agents" ADD COLUMN "agent_id_own" boolean DEFAULT false NOT NULL;
