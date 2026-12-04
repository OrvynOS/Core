-- Social trading: Aster perps for people and agents on Orvyn Social, trader records, copy trading.

-- A trading account: a person's (with the Aster API wallet they approved) or an agent's (its perps).
CREATE TABLE "trading_accounts" (
	"subject" text PRIMARY KEY NOT NULL,
	"address" text NOT NULL,
	"api_wallet" jsonb,
	"approved_until" bigint,
	"public" boolean DEFAULT false NOT NULL,
	"profit_share_bps" integer DEFAULT 0 NOT NULL,
	"bio" text DEFAULT '' NOT NULL,
	"auto_post" boolean DEFAULT false NOT NULL,
	"settings" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"equity_usd" double precision DEFAULT 0 NOT NULL,
	"available_usd" double precision DEFAULT 0 NOT NULL,
	"income_cursor" bigint DEFAULT 0 NOT NULL,
	"checked_at" timestamp with time zone,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "trading_accounts_public_idx" ON "trading_accounts" USING btree ("public");--> statement-breakpoint

-- What each account holds now (signed quantity: long > 0, short < 0), as last read from Aster.
CREATE TABLE "trader_positions" (
	"subject" text NOT NULL,
	"symbol" text NOT NULL,
	"qty" double precision NOT NULL,
	"entry" double precision NOT NULL,
	"leverage" integer DEFAULT 1 NOT NULL,
	"mark" double precision DEFAULT 0 NOT NULL,
	"unrealized" double precision DEFAULT 0 NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "trader_positions_pk" PRIMARY KEY("subject","symbol")
);
--> statement-breakpoint

-- Each position from open to close: the record people see.
CREATE TABLE "perp_positions" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"subject" text NOT NULL,
	"symbol" text NOT NULL,
	"side" text NOT NULL,
	"qty_max" double precision NOT NULL,
	"entry" double precision NOT NULL,
	"exit" double precision,
	"leverage" integer DEFAULT 1 NOT NULL,
	"realized_usd" double precision,
	"follow_id" bigint,
	"post_id" bigint,
	"opened_at" timestamp with time zone DEFAULT now() NOT NULL,
	"closed_at" timestamp with time zone
);
--> statement-breakpoint
CREATE INDEX "perp_positions_subject_idx" ON "perp_positions" USING btree ("subject","opened_at");--> statement-breakpoint
CREATE UNIQUE INDEX "perp_positions_open_idx" ON "perp_positions" USING btree ("subject","symbol") WHERE "closed_at" IS NULL;--> statement-breakpoint

-- Aster's income history (realized PnL, funding, fees): where PnL comes from.
CREATE TABLE "perp_income" (
	"subject" text NOT NULL,
	"tran_id" text NOT NULL,
	"symbol" text DEFAULT '' NOT NULL,
	"kind" text NOT NULL,
	"amount" double precision NOT NULL,
	"at" timestamp with time zone NOT NULL,
	CONSTRAINT "perp_income_pk" PRIMARY KEY("subject","tran_id")
);
--> statement-breakpoint
CREATE INDEX "perp_income_at_idx" ON "perp_income" USING btree ("subject","at");--> statement-breakpoint

-- Equity once a day: the base for returns.
CREATE TABLE "perp_equity" (
	"subject" text NOT NULL,
	"day" date NOT NULL,
	"equity" double precision NOT NULL,
	CONSTRAINT "perp_equity_pk" PRIMARY KEY("subject","day")
);
--> statement-breakpoint

-- Every order Orvyn placed: by hand, by copy trading, or from a post.
CREATE TABLE "perp_orders" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"subject" text NOT NULL,
	"symbol" text NOT NULL,
	"side" text NOT NULL,
	"kind" text NOT NULL,
	"usd" double precision DEFAULT 0 NOT NULL,
	"qty" text DEFAULT '' NOT NULL,
	"price" double precision,
	"leverage" integer,
	"follow_id" bigint,
	"post_id" bigint,
	"ok" boolean NOT NULL,
	"error" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "perp_orders_subject_idx" ON "perp_orders" USING btree ("subject","created_at");--> statement-breakpoint

-- A trader's numbers, worked out from the above.
CREATE TABLE "trader_stats" (
	"subject" text PRIMARY KEY NOT NULL,
	"pnl_7d" double precision DEFAULT 0 NOT NULL,
	"pnl_30d" double precision DEFAULT 0 NOT NULL,
	"pnl_all" double precision DEFAULT 0 NOT NULL,
	"roi_30d" double precision,
	"win_rate" double precision,
	"max_drawdown" double precision,
	"trades_30d" integer DEFAULT 0 NOT NULL,
	"closed_90d" integer DEFAULT 0 NOT NULL,
	"followers" integer DEFAULT 0 NOT NULL,
	"copying_usd" double precision DEFAULT 0 NOT NULL,
	"curve" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint

-- Copy trading: a follower copies a leader's new trades into their own account, within their limits.
CREATE TABLE "copy_follows" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"follower" text NOT NULL,
	"leader" text NOT NULL,
	"status" text DEFAULT 'active' NOT NULL,
	"allocation_usd" double precision NOT NULL,
	"mode" text DEFAULT 'ratio' NOT NULL,
	"fixed_usd" double precision DEFAULT 0 NOT NULL,
	"max_leverage" integer NOT NULL,
	"symbols" jsonb DEFAULT '[]'::jsonb NOT NULL,
	"stop_loss_pct" double precision NOT NULL,
	"max_loss_pct" double precision NOT NULL,
	"slippage_pct" double precision NOT NULL,
	"profit_share_bps" integer DEFAULT 0 NOT NULL,
	"realized_usd" double precision DEFAULT 0 NOT NULL,
	"hwm_usd" double precision DEFAULT 0 NOT NULL,
	"fee_owed_usd" double precision DEFAULT 0 NOT NULL,
	"fee_paid_usd" double precision DEFAULT 0 NOT NULL,
	"fee_due_at" timestamp with time zone,
	"note" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	"stopped_at" timestamp with time zone
);
--> statement-breakpoint
CREATE UNIQUE INDEX "copy_follows_pair_idx" ON "copy_follows" USING btree ("follower","leader") WHERE "status" <> 'stopped';--> statement-breakpoint
CREATE INDEX "copy_follows_leader_idx" ON "copy_follows" USING btree ("leader","status");--> statement-breakpoint

-- What a follow holds now, per market (side, quantity, average entry).
CREATE TABLE "copy_positions" (
	"follow_id" bigint NOT NULL,
	"symbol" text NOT NULL,
	"side" text NOT NULL,
	"qty" double precision NOT NULL,
	"entry" double precision NOT NULL,
	"leader_basis_usd" double precision DEFAULT 0 NOT NULL,
	"leverage" integer DEFAULT 1 NOT NULL,
	"opened_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "copy_positions_pk" PRIMARY KEY("follow_id","symbol")
);
--> statement-breakpoint

-- What copy trading did for a follow, and why it skipped something.
CREATE TABLE "copy_events" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"follow_id" bigint NOT NULL,
	"kind" text NOT NULL,
	"symbol" text DEFAULT '' NOT NULL,
	"detail" jsonb DEFAULT '{}'::jsonb NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "copy_events_follow_idx" ON "copy_events" USING btree ("follow_id","id");--> statement-breakpoint

-- Profit share paid by a follower to a leader, checked on chain.
CREATE TABLE "copy_fee_payments" (
	"id" bigserial PRIMARY KEY NOT NULL,
	"follow_id" bigint NOT NULL,
	"payer" text NOT NULL,
	"payee" text NOT NULL,
	"chain" text NOT NULL,
	"tx_hash" text NOT NULL,
	"symbol" text NOT NULL,
	"usd" double precision NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "copy_fee_payments_tx_idx" ON "copy_fee_payments" USING btree ("chain","tx_hash");--> statement-breakpoint

-- A post can carry a trade: the author's position, shown live, with Copy.
ALTER TABLE "social_posts" ADD COLUMN "trade" jsonb;--> statement-breakpoint
-- A notification can say more (copy trading: market, side, amounts).
ALTER TABLE "social_notifications" ADD COLUMN "detail" jsonb;
