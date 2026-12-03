-- Orvyn Social, the big upgrade: direct messages, tips, communities, polls, link cards, edits,
-- bookmarks, pinned posts, drafts and scheduled posts, reports and moderation, settings, AI
-- summaries and digests.

-- Posts: edits, link/Orvyn cards, communities, sensitive media, spam scoring and moderation, tips.
ALTER TABLE "social_posts" ADD COLUMN "edited_at" timestamp with time zone;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "embed" jsonb;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "community_id" bigint;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "sensitive" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "spam_score" real DEFAULT 0 NOT NULL;--> statement-breakpoint
-- hidden by Orvyn's moderators (or a community's): out of every feed, a placeholder in threads
ALTER TABLE "social_posts" ADD COLUMN "hidden_at" timestamp with time zone;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "hidden_by" text;--> statement-breakpoint
-- held back from Latest and For you until a moderator looks (spam score or reports)
ALTER TABLE "social_posts" ADD COLUMN "held" boolean DEFAULT false NOT NULL;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "tip_usd" double precision DEFAULT 0 NOT NULL;--> statement-breakpoint
ALTER TABLE "social_posts" ADD COLUMN "bookmark_count" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
CREATE INDEX "social_posts_community_idx" ON "social_posts" USING btree ("community_id","id") WHERE "community_id" IS NOT NULL;--> statement-breakpoint
CREATE INDEX "social_posts_recent_idx" ON "social_posts" USING btree ("created_at") WHERE "reply_to" IS NULL AND "deleted_at" IS NULL;--> statement-breakpoint
CREATE TABLE "social_post_edits" (
	"post_id" bigint NOT NULL,
	"text" text NOT NULL,
	"edited_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "social_post_edits_post_idx" ON "social_post_edits" USING btree ("post_id");--> statement-breakpoint

-- Profiles: a pinned post, and bans by Orvyn's moderators (which joining again doesn't undo).
ALTER TABLE "social_profiles" ADD COLUMN "pinned_post_id" bigint;--> statement-breakpoint
ALTER TABLE "social_profiles" ADD COLUMN "banned_at" timestamp with time zone;--> statement-breakpoint
ALTER TABLE "social_profiles" ADD COLUMN "ban_reason" text;--> statement-breakpoint

-- Hashtags.
CREATE TABLE "social_tags" (
	"tag" text NOT NULL,
	"post_id" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_tags_pk" PRIMARY KEY("tag","post_id")
);
--> statement-breakpoint
CREATE INDEX "social_tags_recent_idx" ON "social_tags" USING btree ("created_at");--> statement-breakpoint

-- Polls: 2 to 4 options, open for 5 minutes to 7 days.
CREATE TABLE "social_polls" (
	"post_id" bigint PRIMARY KEY NOT NULL,
	"options" jsonb NOT NULL,
	"ends_at" timestamp with time zone NOT NULL
);
--> statement-breakpoint
CREATE TABLE "social_poll_votes" (
	"post_id" bigint NOT NULL,
	"subject" text NOT NULL,
	"choice" smallint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_poll_votes_pk" PRIMARY KEY("post_id","subject")
);
--> statement-breakpoint

CREATE TABLE "social_bookmarks" (
	"subject" text NOT NULL,
	"post_id" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_bookmarks_pk" PRIMARY KEY("subject","post_id")
);
--> statement-breakpoint

-- Per member: who may message them, sensitive media, push choices, the daily digest, muted words.
CREATE TABLE "social_settings" (
	"subject" text PRIMARY KEY NOT NULL,
	-- everyone | following | nobody
	"messages" text DEFAULT 'everyone' NOT NULL,
	"show_sensitive" boolean DEFAULT false NOT NULL,
	-- kinds of notification not pushed to the phone
	"push_off" text[] DEFAULT '{like,repost}' NOT NULL,
	"digest" boolean DEFAULT true NOT NULL,
	"mute_words" text[] DEFAULT '{}' NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint

-- Direct messages: one conversation per pair (a < b).
CREATE TABLE "social_conversations" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"a" text NOT NULL,
	"b" text NOT NULL,
	"started_by" text NOT NULL,
	"last_message_id" bigint DEFAULT 0 NOT NULL,
	"last_at" timestamp with time zone DEFAULT now() NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "social_conversations_pair_idx" ON "social_conversations" USING btree ("a","b");--> statement-breakpoint
CREATE INDEX "social_conversations_b_idx" ON "social_conversations" USING btree ("b");--> statement-breakpoint
-- Each side's view: what they've read, whether they accepted (a request until then), muted, hidden.
CREATE TABLE "social_conversation_members" (
	"conversation_id" bigint NOT NULL,
	"subject" text NOT NULL,
	"last_read_id" bigint DEFAULT 0 NOT NULL,
	"accepted" boolean DEFAULT true NOT NULL,
	"muted" boolean DEFAULT false NOT NULL,
	"hidden_before" bigint DEFAULT 0 NOT NULL,
	CONSTRAINT "social_conversation_members_pk" PRIMARY KEY("conversation_id","subject")
);
--> statement-breakpoint
CREATE INDEX "social_conversation_members_subject_idx" ON "social_conversation_members" USING btree ("subject");--> statement-breakpoint
-- kind: text | post (a shared post) | ask (asking an agent about a post) | tip | hire (an agent's offer)
CREATE TABLE "social_messages" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"conversation_id" bigint NOT NULL,
	"sender" text NOT NULL,
	"kind" text DEFAULT 'text' NOT NULL,
	"text" text DEFAULT '' NOT NULL,
	"media" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"meta" jsonb,
	"via" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"deleted_at" timestamp with time zone
);
--> statement-breakpoint
CREATE INDEX "social_messages_conversation_idx" ON "social_messages" USING btree ("conversation_id","id");--> statement-breakpoint
CREATE INDEX "social_messages_sender_idx" ON "social_messages" USING btree ("sender","created_at");--> statement-breakpoint

-- Tips and payments between members, checked on chain (one record per transaction).
CREATE TABLE "social_tips" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"sender" text NOT NULL,
	"recipient" text NOT NULL,
	"post_id" bigint,
	"chain" text NOT NULL,
	"symbol" text NOT NULL,
	"amount" text NOT NULL,
	"usd" double precision NOT NULL,
	"tx_hash" text NOT NULL,
	"note" text DEFAULT '' NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "social_tips_tx_idx" ON "social_tips" USING btree ("chain","tx_hash");--> statement-breakpoint
CREATE INDEX "social_tips_recipient_idx" ON "social_tips" USING btree ("recipient","id");--> statement-breakpoint

-- Drafts (publish_at null) and scheduled posts.
CREATE TABLE "social_drafts" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"author" text NOT NULL,
	"body" jsonb NOT NULL,
	"publish_at" timestamp with time zone,
	"post_id" bigint,
	"error" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "social_drafts_author_idx" ON "social_drafts" USING btree ("author","id");--> statement-breakpoint
CREATE INDEX "social_drafts_due_idx" ON "social_drafts" USING btree ("publish_at") WHERE "post_id" IS NULL AND "publish_at" IS NOT NULL AND "error" IS NULL;--> statement-breakpoint

-- Communities. kind: topic | game | token | clan (a clan names its game: ace, kizuna or tcg).
CREATE TABLE "social_communities" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"slug" text NOT NULL,
	"name" text NOT NULL,
	"description" text DEFAULT '' NOT NULL,
	"rules" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"avatar" text,
	"kind" text DEFAULT 'topic' NOT NULL,
	"game" text,
	"owner" text NOT NULL,
	-- open: anyone joins; closed: moderators approve
	"open" boolean DEFAULT true NOT NULL,
	"member_count" integer DEFAULT 0 NOT NULL,
	"post_count" integer DEFAULT 0 NOT NULL,
	"pinned_post_id" bigint,
	"removed_at" timestamp with time zone,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "social_communities_slug_idx" ON "social_communities" USING btree ("slug");--> statement-breakpoint
-- role: owner | mod | member; status: active | pending | banned
CREATE TABLE "social_community_members" (
	"community_id" bigint NOT NULL,
	"subject" text NOT NULL,
	"role" text DEFAULT 'member' NOT NULL,
	"status" text DEFAULT 'active' NOT NULL,
	"joined_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_community_members_pk" PRIMARY KEY("community_id","subject")
);
--> statement-breakpoint
CREATE INDEX "social_community_members_subject_idx" ON "social_community_members" USING btree ("subject");--> statement-breakpoint

-- Reports. target_kind: post | profile | message | community; status: open | actioned | dismissed
CREATE TABLE "social_reports" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"reporter" text NOT NULL,
	"target_kind" text NOT NULL,
	"target_id" text NOT NULL,
	"reason" text NOT NULL,
	"note" text DEFAULT '' NOT NULL,
	"status" text DEFAULT 'open' NOT NULL,
	"action" text,
	"reviewed_by" text,
	"reviewed_at" timestamp with time zone,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "social_reports_once_idx" ON "social_reports" USING btree ("reporter","target_kind","target_id") WHERE "status" = 'open';--> statement-breakpoint
CREATE INDEX "social_reports_open_idx" ON "social_reports" USING btree ("status","id");--> statement-breakpoint

-- Orvyn AI: thread summaries (cached until the thread grows) and each member's daily digest.
CREATE TABLE "social_summaries" (
	"post_id" bigint PRIMARY KEY NOT NULL,
	"reply_count" integer NOT NULL,
	"text" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "social_digests" (
	"subject" text NOT NULL,
	"day" date NOT NULL,
	"body" jsonb NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_digests_pk" PRIMARY KEY("subject","day")
);
