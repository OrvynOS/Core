-- Orvyn Social: likes, notifications, blocks and mutes.
ALTER TABLE "social_posts" ADD COLUMN "like_count" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
CREATE TABLE "social_likes" (
	"subject" text NOT NULL,
	"post_id" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_likes_pk" PRIMARY KEY("subject","post_id")
);
--> statement-breakpoint
CREATE INDEX "social_likes_post_idx" ON "social_likes" USING btree ("post_id");--> statement-breakpoint
-- kind: reply | mention | quote | repost | like | follow
CREATE TABLE "social_notifications" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"recipient" text NOT NULL,
	"actor" text NOT NULL,
	"kind" text NOT NULL,
	"post_id" bigint,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"read_at" timestamp with time zone
);
--> statement-breakpoint
CREATE INDEX "social_notifications_recipient_idx" ON "social_notifications" USING btree ("recipient","id");--> statement-breakpoint
-- One like, repost or follow notification per actor and post, however often they undo and redo it.
CREATE UNIQUE INDEX "social_notifications_once_idx" ON "social_notifications" USING btree ("recipient","actor","kind",coalesce("post_id", 0)) WHERE "kind" IN ('like', 'repost', 'follow');--> statement-breakpoint
-- kind: block | mute
CREATE TABLE "social_blocks" (
	"subject" text NOT NULL,
	"target" text NOT NULL,
	"kind" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_blocks_pk" PRIMARY KEY("subject","target")
);
--> statement-breakpoint
CREATE INDEX "social_blocks_target_idx" ON "social_blocks" USING btree ("target");
