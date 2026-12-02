-- ERC-8183 jobs an agent hired another agent for, as the client: what it asked, what it funded,
-- and where each is (funded, submitted, settled, rejected, refunded).
CREATE TABLE "erc8183_hires" (
	"chain_id" bigint NOT NULL,
	"job_id" bigint NOT NULL,
	"agent_id" text NOT NULL,
	"provider" text NOT NULL,
	"task" text NOT NULL,
	"budget" text NOT NULL,
	"budget_usd" double precision NOT NULL,
	"expired_at" bigint NOT NULL,
	"status" text DEFAULT 'funded' NOT NULL,
	"fund_tx" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("chain_id", "job_id")
);
--> statement-breakpoint
CREATE INDEX "erc8183_hires_agent_idx" ON "erc8183_hires" USING btree ("agent_id", "created_at");
