-- Orvyn Points: earned by people for what they and their agents do on Orvyn, and for joining with
-- a Binance Agent ID on chain (OrvynPoints on BNB Chain). Points aren't a token and have no cash value.
CREATE TABLE "points_ledger" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"account" text NOT NULL,
	"kind" text NOT NULL,
	"points" integer NOT NULL,
	-- what earned it, once: "post:123", "join:0x...", "referral:0x..."
	"ref" text NOT NULL,
	"at" timestamp with time zone NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "points_ledger_ref_unique" UNIQUE("ref")
);
--> statement-breakpoint
CREATE INDEX "points_ledger_account_idx" ON "points_ledger" USING btree ("account", "kind", "at");
--> statement-breakpoint
-- Who referred whom (accounts). Set once, from a referral link or from joining on chain.
CREATE TABLE "points_referrals" (
	"account" text PRIMARY KEY NOT NULL,
	"referrer" text NOT NULL,
	"via" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "points_referrals_referrer_idx" ON "points_referrals" USING btree ("referrer");
--> statement-breakpoint
-- Wallets that joined OrvynPoints on chain (each holds a Binance Agent ID), and their check-ins.
CREATE TABLE "points_members" (
	"wallet" text PRIMARY KEY NOT NULL,
	"referrer_wallet" text,
	"tx" text NOT NULL,
	"block" bigint NOT NULL,
	"joined_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "points_checkins" (
	"wallet" text NOT NULL,
	"day" bigint NOT NULL,
	"tx" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "points_checkins_pk" PRIMARY KEY("wallet", "day")
);
--> statement-breakpoint
-- How far OrvynPoints' events have been read.
CREATE TABLE "points_cursor" (
	"contract" text PRIMARY KEY NOT NULL,
	"last_block" bigint NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
-- Bringing points on chain: each epoch is a Merkle root of every wallet's cumulative total.
CREATE TABLE "points_epochs" (
	"epoch" bigint PRIMARY KEY NOT NULL,
	"root" text NOT NULL,
	"wallets" integer NOT NULL,
	"total" bigint NOT NULL,
	"tx" text,
	"error" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"posted_at" timestamp with time zone
);
--> statement-breakpoint
CREATE TABLE "points_allocations" (
	"epoch" bigint NOT NULL,
	"wallet" text NOT NULL,
	"account" text NOT NULL,
	"total" bigint NOT NULL,
	"proof" text[] NOT NULL,
	CONSTRAINT "points_allocations_pk" PRIMARY KEY("epoch", "wallet")
);
--> statement-breakpoint
-- What the contract says each wallet has been credited and has spent (from its events).
CREATE TABLE "points_wallets" (
	"wallet" text PRIMARY KEY NOT NULL,
	"credited" bigint DEFAULT 0 NOT NULL,
	"redeemed" bigint DEFAULT 0 NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
-- Redemptions: token rewards are paid on chain; perks and merch are orders Orvyn delivers.
CREATE TABLE "points_orders" (
	"order_id" bigint PRIMARY KEY NOT NULL,
	"wallet" text NOT NULL,
	"reward_id" bigint NOT NULL,
	"units" bigint NOT NULL,
	"points" bigint NOT NULL,
	"state" text DEFAULT 'open' NOT NULL,
	"note" text,
	"tx" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "points_orders_wallet_idx" ON "points_orders" USING btree ("wallet");
