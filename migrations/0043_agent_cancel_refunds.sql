-- Cancelling an Orvyn agent, and the refund of its hosting payments inside the refund window.
ALTER TABLE "agents" ADD COLUMN IF NOT EXISTS "cancelled_at" timestamp with time zone;--> statement-breakpoint
CREATE TABLE IF NOT EXISTS "agent_refunds" (
  "id" serial PRIMARY KEY,
  "agent_id" text NOT NULL,
  "account_id" text NOT NULL,
  "window_hours" integer NOT NULL,
  "launchpad" text NOT NULL,
  "status" text NOT NULL DEFAULT 'pending',
  "items" jsonb NOT NULL DEFAULT '[]'::jsonb,
  "note" text,
  "requested_at" timestamp with time zone NOT NULL DEFAULT now(),
  "decided_at" timestamp with time zone,
  "decided_by" text
);--> statement-breakpoint
CREATE UNIQUE INDEX IF NOT EXISTS "agent_refunds_agent" ON "agent_refunds" ("agent_id");
