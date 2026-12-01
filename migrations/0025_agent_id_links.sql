-- Which person ("user:0x...") or agent ("agent:<id>") each Agent ID is linked to: one at a time.
CREATE TABLE "agent_id_links" (
	"label" text PRIMARY KEY NOT NULL,
	"holder" text NOT NULL,
	"wallet" text NOT NULL,
	"verified_at" timestamp with time zone DEFAULT now() NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "agent_id_links_holder_idx" ON "agent_id_links" USING btree ("holder");
--> statement-breakpoint
INSERT INTO "agent_id_links" ("label", "holder", "wallet", "verified_at")
SELECT lower("agent_id_name"), 'agent:' || "id", lower("evm_address"), coalesce("agent_id_verified_at", now()) FROM "agents" WHERE "agent_id_name" IS NOT NULL
ON CONFLICT DO NOTHING;
--> statement-breakpoint
INSERT INTO "agent_id_links" ("label", "holder", "wallet", "verified_at")
SELECT "handle", "subject", substr("subject", 6), "verified_at" FROM "social_profiles" WHERE "kind" = 'user' AND "subject" LIKE 'user:0x%' AND NOT "suspended"
ON CONFLICT DO NOTHING;
--> statement-breakpoint
-- Players from before this keep their Orvyn ID and can keep playing.
ALTER TABLE "arena_players" ADD COLUMN "legacy" boolean DEFAULT true NOT NULL;
--> statement-breakpoint
ALTER TABLE "arena_players" ALTER COLUMN "legacy" SET DEFAULT false;
