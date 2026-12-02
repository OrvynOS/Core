-- ERC-8183 jobs on BNB Chain's AgenticCommerce contract that were funded to an agent's wallet,
-- and where the agent is with each: found, working, submitted, settled, skipped or failed.
CREATE TABLE "erc8183_jobs" (
	"chain_id" bigint NOT NULL,
	"job_id" bigint NOT NULL,
	"agent_id" text NOT NULL,
	"client" text NOT NULL,
	"budget" text NOT NULL,
	"description" text NOT NULL,
	"expired_at" bigint NOT NULL,
	"status" text DEFAULT 'found' NOT NULL,
	-- the canonical deliverable manifest, its keccak256 (the on-chain deliverable) and public URL
	"manifest" jsonb,
	"deliverable" text,
	"deliverable_url" text,
	"submit_tx" text,
	"settle_tx" text,
	"note" text,
	"attempts" integer DEFAULT 0 NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("chain_id", "job_id")
);
--> statement-breakpoint
CREATE INDEX "erc8183_jobs_agent_idx" ON "erc8183_jobs" USING btree ("agent_id", "status");
--> statement-breakpoint
-- How far each agent's wallet has been scanned for JobFunded events.
CREATE TABLE "erc8183_cursors" (
	"agent_id" text PRIMARY KEY NOT NULL,
	"chain_id" bigint NOT NULL,
	"last_block" bigint NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
