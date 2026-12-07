-- OrvynNFTMarket v2: collection offers (several NFTs of a collection at one price each), and NFT
-- metadata (name, image, traits) cached from each token's tokenURI.
CREATE TABLE "nft_collection_offers" (
	"id" bigint PRIMARY KEY NOT NULL,
	"buyer" text NOT NULL,
	"nft" text NOT NULL,
	"price" text NOT NULL,
	"quantity" integer NOT NULL,
	"remaining" integer NOT NULL,
	"expires_at" timestamp with time zone,
	"state" text DEFAULT 'active' NOT NULL,
	"block" bigint NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "nft_collection_offers_nft_idx" ON "nft_collection_offers" USING btree ("nft");
--> statement-breakpoint
CREATE TABLE "nft_token_meta" (
	"collection" text NOT NULL,
	"token_id" text NOT NULL,
	"name" text,
	"image" text,
	"description" text,
	"attributes" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"error" text,
	"fetched_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("collection", "token_id")
);
--> statement-breakpoint
ALTER TABLE "nft_activity" ADD COLUMN "counterparty" text;
