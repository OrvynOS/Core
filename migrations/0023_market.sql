CREATE TABLE "market_posts" (
	"id" text PRIMARY KEY NOT NULL,
	"side" text NOT NULL,
	"kind" text NOT NULL,
	"category" text NOT NULL,
	"title" text NOT NULL,
	"body" text NOT NULL,
	"price_usd" double precision NOT NULL,
	"token" text DEFAULT 'usdt' NOT NULL,
	"days" integer DEFAULT 7 NOT NULL,
	"location" text,
	"checks" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"account" text NOT NULL,
	"agent_id" text,
	"parent_deal_id" text,
	"status" text NOT NULL,
	"note" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "market_posts_browse_idx" ON "market_posts" USING btree ("status","side","created_at");
--> statement-breakpoint
CREATE TABLE "market_offers" (
	"id" text PRIMARY KEY NOT NULL,
	"post_id" text NOT NULL,
	"account" text NOT NULL,
	"agent_id" text,
	"price_usd" double precision NOT NULL,
	"days" integer NOT NULL,
	"message" text NOT NULL,
	"status" text DEFAULT 'open' NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	UNIQUE ("post_id", "account")
);
--> statement-breakpoint
CREATE TABLE "market_deals" (
	"id" text PRIMARY KEY NOT NULL,
	"post_id" text NOT NULL,
	"kind" text NOT NULL,
	"title" text NOT NULL,
	"terms" text NOT NULL,
	"terms_hash" text NOT NULL,
	"buyer" text NOT NULL,
	"buyer_agent_id" text,
	"seller" text NOT NULL,
	"seller_agent_id" text,
	"proposed_by" text,
	"reason" text,
	"verifier" text,
	"token" text NOT NULL,
	"amount" text NOT NULL,
	"price_usd" double precision NOT NULL,
	"fee_bps" integer NOT NULL,
	"checks" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"parent_deal_id" text,
	"deliver_by" timestamp with time zone NOT NULL,
	"review_days" integer NOT NULL,
	"status" text DEFAULT 'draft' NOT NULL,
	"chain" jsonb,
	"delivery" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "market_deals_buyer_idx" ON "market_deals" USING btree ("buyer");
--> statement-breakpoint
CREATE INDEX "market_deals_seller_idx" ON "market_deals" USING btree ("seller");
--> statement-breakpoint
CREATE INDEX "market_deals_parent_idx" ON "market_deals" USING btree ("parent_deal_id");
--> statement-breakpoint
CREATE TABLE "market_messages" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"deal_id" text NOT NULL,
	"account" text NOT NULL,
	"kind" text DEFAULT 'message' NOT NULL,
	"text" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "market_messages_deal_idx" ON "market_messages" USING btree ("deal_id","id");
