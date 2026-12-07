-- NFTs and token launches on BNB Chain, read from OrvynNFTLaunchpad, its collections, OrvynGenesis,
-- OrvynNFTMarket and OrvynTokenLauncher. Amounts are wei, as text.
CREATE TABLE "nft_collections" (
	"address" text PRIMARY KEY NOT NULL,
	"kind" text DEFAULT 'launchpad' NOT NULL,
	"creator" text NOT NULL,
	"made_by" text NOT NULL,
	"name" text NOT NULL,
	"symbol" text NOT NULL,
	"max_supply" bigint NOT NULL,
	"mode" smallint DEFAULT 0 NOT NULL,
	"price" text DEFAULT '0' NOT NULL,
	"step" text DEFAULT '0' NOT NULL,
	"currency" text DEFAULT 'BNB' NOT NULL,
	"min_points" bigint DEFAULT 0 NOT NULL,
	"minted" bigint DEFAULT 0 NOT NULL,
	"draft" text,
	"block" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "nft_tokens" (
	"collection" text NOT NULL,
	"token_id" text NOT NULL,
	"owner" text NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("collection", "token_id")
);
--> statement-breakpoint
CREATE INDEX "nft_tokens_owner_idx" ON "nft_tokens" USING btree ("owner");
--> statement-breakpoint
CREATE TABLE "nft_listings" (
	"id" bigint PRIMARY KEY NOT NULL,
	"seller" text NOT NULL,
	"nft" text NOT NULL,
	"token_id" text NOT NULL,
	"price" text NOT NULL,
	"expires_at" timestamp with time zone,
	"state" text DEFAULT 'active' NOT NULL,
	"buyer" text,
	"block" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "nft_listings_nft_idx" ON "nft_listings" USING btree ("nft", "token_id");
--> statement-breakpoint
CREATE TABLE "nft_offers" (
	"id" bigint PRIMARY KEY NOT NULL,
	"buyer" text NOT NULL,
	"nft" text NOT NULL,
	"token_id" text NOT NULL,
	"amount" text NOT NULL,
	"expires_at" timestamp with time zone,
	"state" text DEFAULT 'active' NOT NULL,
	"seller" text,
	"block" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "nft_offers_nft_idx" ON "nft_offers" USING btree ("nft", "token_id");
--> statement-breakpoint
-- Every mint and sale, for activity and points.
CREATE TABLE "nft_activity" (
	"tx" text NOT NULL,
	"log_index" integer NOT NULL,
	"kind" text NOT NULL,
	"wallet" text NOT NULL,
	"nft" text NOT NULL,
	"token_id" text,
	"quantity" bigint DEFAULT 1 NOT NULL,
	"amount" text DEFAULT '0' NOT NULL,
	"currency" text DEFAULT 'BNB' NOT NULL,
	"block" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("tx", "log_index")
);
--> statement-breakpoint
CREATE INDEX "nft_activity_wallet_idx" ON "nft_activity" USING btree ("wallet");
--> statement-breakpoint
-- Metadata Orvyn hosts for a collection before it's made: its base URI points here.
CREATE TABLE "nft_drafts" (
	"id" text PRIMARY KEY NOT NULL,
	"account" text NOT NULL,
	"wallet" text NOT NULL,
	"name" text NOT NULL,
	"symbol" text NOT NULL,
	"description" text DEFAULT '' NOT NULL,
	"image" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "launch_tokens" (
	"token" text PRIMARY KEY NOT NULL,
	"creator" text NOT NULL,
	"launcher" text NOT NULL,
	"pool" text NOT NULL,
	"position_id" text NOT NULL,
	"name" text NOT NULL,
	"symbol" text NOT NULL,
	"meta" text DEFAULT '' NOT NULL,
	"orvyn_per_token" text NOT NULL,
	"block" bigint NOT NULL,
	"tx" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "chain_cursors" (
	"name" text PRIMARY KEY NOT NULL,
	"last_block" bigint NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
