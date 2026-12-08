-- X quests on Orvyn Points: a person connects their X account (X's own OAuth 2.0), then Orvyn checks
-- with the X API that they follow Orvyn, reposted or liked a post the admin picked, or posted about Orvyn.
CREATE TABLE IF NOT EXISTS "x_oauth_states" (
  "state" text PRIMARY KEY,
  "account_id" text NOT NULL,
  "verifier_encrypted" text NOT NULL,
  "expires_at" timestamp with time zone NOT NULL
);--> statement-breakpoint
CREATE TABLE IF NOT EXISTS "x_links" (
  "account_id" text PRIMARY KEY,
  "x_user_id" text NOT NULL,
  "username" text NOT NULL,
  "name" text,
  "access_token_encrypted" text NOT NULL,
  "refresh_token_encrypted" text,
  "expires_at" timestamp with time zone,
  "linked_at" timestamp with time zone NOT NULL DEFAULT now(),
  "checked_at" timestamp with time zone
);--> statement-breakpoint
CREATE UNIQUE INDEX IF NOT EXISTS "x_links_user" ON "x_links" ("x_user_id");--> statement-breakpoint
-- the posts people repost or like for points, picked by the admin
CREATE TABLE IF NOT EXISTS "x_quest_posts" (
  "id" serial PRIMARY KEY,
  "tweet_id" text NOT NULL,
  "label" text NOT NULL,
  "active" boolean NOT NULL DEFAULT true,
  "created_at" timestamp with time zone NOT NULL DEFAULT now()
);--> statement-breakpoint
CREATE UNIQUE INDEX IF NOT EXISTS "x_quest_posts_tweet" ON "x_quest_posts" ("tweet_id");--> statement-breakpoint
-- what the X API confirmed; points.rs reads these. `ref` carries the X account or post, so the same
-- X account can't earn twice through two Orvyn accounts.
CREATE TABLE IF NOT EXISTS "x_quest_done" (
  "ref" text PRIMARY KEY,
  "account_id" text NOT NULL,
  "kind" text NOT NULL,
  "at" timestamp with time zone NOT NULL DEFAULT now()
);
--> statement-breakpoint
-- the first post to repost or like
INSERT INTO "x_quest_posts" ("tweet_id", "label") VALUES ('2130329354647593361', 'Repost or like our post on X') ON CONFLICT ("tweet_id") DO NOTHING;
