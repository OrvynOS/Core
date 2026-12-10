-- 1 USDT for finishing Orvyn Quests' "Start here" (an Agent ID, joined on chain, points claimed on
-- chain, X connected and @OrvynOS followed, a qualified invite). One per account, recorded by the
-- points sweep; Orvyn pays them in batches and marks each batch paid with its transaction.
CREATE TABLE IF NOT EXISTS "quest_usdt_rewards" (
  "account" text PRIMARY KEY,
  "wallet" text NOT NULL,
  "completed_at" timestamp with time zone NOT NULL DEFAULT now(),
  "paid_tx" text,
  "paid_at" timestamp with time zone,
  "paid_by" text
);--> statement-breakpoint
CREATE INDEX IF NOT EXISTS "quest_usdt_rewards_unpaid" ON "quest_usdt_rewards" ("completed_at") WHERE "paid_tx" IS NULL;
