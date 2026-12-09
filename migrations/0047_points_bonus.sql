-- Bonus points: Orvyn's admins give points to people (an Orvyn ID or an account), with a reason.
-- Each grant is a row here and a "bonus" row in points_ledger (ref "bonus:<id>"), so it counts in
-- totals, the leaderboard and the next root on chain like any other points.
CREATE TABLE IF NOT EXISTS "points_bonuses" (
  "id" bigserial PRIMARY KEY,
  "account" text NOT NULL,
  "points" integer NOT NULL,
  "reason" text NOT NULL,
  "granted_by" text NOT NULL,
  "created_at" timestamp with time zone NOT NULL DEFAULT now()
);--> statement-breakpoint
CREATE INDEX IF NOT EXISTS "points_bonuses_account" ON "points_bonuses" ("account");
