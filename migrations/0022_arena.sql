CREATE TABLE "arena_players" (
	"account_id" text PRIMARY KEY NOT NULL,
	"handle" text NOT NULL,
	"character" text DEFAULT 'akane' NOT NULL,
	"car" text DEFAULT 'aurelia-gt' NOT NULL,
	"paint" text DEFAULT '#e8eef5' NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "arena_players_handle_idx" ON "arena_players" USING btree ("handle");
--> statement-breakpoint
CREATE TABLE "arena_ratings" (
	"account_id" text NOT NULL,
	"game" text NOT NULL,
	"rating" integer DEFAULT 1000 NOT NULL,
	"wins" integer DEFAULT 0 NOT NULL,
	"losses" integer DEFAULT 0 NOT NULL,
	"draws" integer DEFAULT 0 NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("account_id", "game")
);
--> statement-breakpoint
CREATE INDEX "arena_ratings_board_idx" ON "arena_ratings" USING btree ("game", "rating");
--> statement-breakpoint
CREATE TABLE "arena_matches" (
	"id" text PRIMARY KEY NOT NULL,
	"game" text NOT NULL,
	"mode" text NOT NULL,
	"status" text NOT NULL,
	"seats" integer NOT NULL,
	"players" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"config" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"token" text,
	"stake" text,
	"join_by" timestamp with time zone,
	"seed" text NOT NULL,
	"seed_hash" text NOT NULL,
	"actions" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"result" jsonb,
	"winner" text,
	"settle_tx" text,
	"created_by" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"started_at" timestamp with time zone,
	"ended_at" timestamp with time zone
);
--> statement-breakpoint
CREATE INDEX "arena_matches_open_idx" ON "arena_matches" USING btree ("game", "status");
--> statement-breakpoint
CREATE TABLE "arena_match_players" (
	"match_id" text NOT NULL,
	"account_id" text NOT NULL,
	"seat" integer NOT NULL,
	"joined_tx" text,
	"place" integer,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("match_id", "account_id")
);
--> statement-breakpoint
CREATE INDEX "arena_match_players_account_idx" ON "arena_match_players" USING btree ("account_id", "created_at");
--> statement-breakpoint
CREATE TABLE "ace_times" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"account_id" text NOT NULL,
	"track" text NOT NULL,
	"car" text NOT NULL,
	"ticks" integer NOT NULL,
	"best_lap" integer,
	"inputs" bytea NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "ace_times_board_idx" ON "ace_times" USING btree ("track", "ticks");
--> statement-breakpoint
CREATE TABLE "kizuna_decks" (
	"account_id" text NOT NULL,
	"id" text NOT NULL,
	"name" text NOT NULL,
	"leader" text NOT NULL,
	"cards" jsonb NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("account_id", "id")
);
