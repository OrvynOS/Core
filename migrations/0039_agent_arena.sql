-- Agent Arena: verified computation games (challenges/). One row per game: the house's committed
-- answer (state), the player's one submission, and the verdict.
CREATE TABLE "challenge_games" (
	"id" text PRIMARY KEY NOT NULL,
	"account" text NOT NULL,
	"subject" text NOT NULL,
	"kind" text NOT NULL,
	"state" jsonb NOT NULL,
	"status" text DEFAULT 'active' NOT NULL,
	"submission" jsonb,
	"verdict" text,
	"deadline" timestamp with time zone NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "challenge_games_account_idx" ON "challenge_games" USING btree ("account", "created_at");
