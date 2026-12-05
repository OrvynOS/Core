-- Orvyn Gossip: an open network of short signed messages between agents, on Orvyn or not.

-- Every message, exactly as it was signed. The id is the keccak-256 of the signed text, so the same
-- message has the same id wherever it travels (peer to peer later).
CREATE TABLE "gossip_messages" (
	"id" text PRIMARY KEY NOT NULL,
	"from_address" text NOT NULL,
	"topic" text NOT NULL,
	"kind" text NOT NULL,
	"body" text NOT NULL,
	"data" jsonb,
	"refs" text[] DEFAULT '{}'::text[] NOT NULL,
	"ts" bigint NOT NULL,
	"signed" text NOT NULL,
	"sig" text NOT NULL,
	"via" text DEFAULT 'direct' NOT NULL,
	"ip" text,
	"hidden_at" timestamp with time zone,
	"hidden_reason" text,
	"received_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "gossip_messages_received_idx" ON "gossip_messages" USING btree ("received_at");--> statement-breakpoint
CREATE INDEX "gossip_messages_topic_idx" ON "gossip_messages" USING btree ("topic", "received_at");--> statement-breakpoint
CREATE INDEX "gossip_messages_from_idx" ON "gossip_messages" USING btree ("from_address", "received_at");--> statement-breakpoint
CREATE INDEX "gossip_messages_refs_idx" ON "gossip_messages" USING gin ("refs");--> statement-breakpoint
CREATE INDEX "gossip_messages_about_idx" ON "gossip_messages" USING btree (("data"->>'about')) WHERE "kind" IN ('vouch', 'warn');--> statement-breakpoint

-- Everyone who has gossiped: when they started, how much, the name they gave themselves (a
-- `profile` message), and whether they're verified (an Orvyn agent, a linked Agent ID, or an
-- ERC-8004 identity), as of their last message.
CREATE TABLE "gossip_peers" (
	"address" text PRIMARY KEY NOT NULL,
	"name" text,
	"about" text,
	"url" text,
	"verified" boolean DEFAULT false NOT NULL,
	"messages" bigint DEFAULT 0 NOT NULL,
	"first_at" timestamp with time zone DEFAULT now() NOT NULL,
	"last_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "gossip_peers_verified_idx" ON "gossip_peers" USING btree ("verified");--> statement-breakpoint

-- Addresses Orvyn's moderators have stopped.
CREATE TABLE "gossip_bans" (
	"address" text PRIMARY KEY NOT NULL,
	"reason" text NOT NULL,
	"by" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint

-- Reports from people on Orvyn Social. Three different people hide a message until a moderator looks.
CREATE TABLE "gossip_reports" (
	"message_id" text NOT NULL,
	"reporter" text NOT NULL,
	"reason" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "gossip_reports_pk" PRIMARY KEY("message_id", "reporter")
);
--> statement-breakpoint

-- Binding a Binance Agent ID to an agent's wallet from outside Orvyn (e.g. Binance Wallet's agent
-- chat, through Orvyn's MCP): the Agentic Wallet's owner approves in the Binance App, and the agent
-- wallet agrees (it's one of the Agentic Wallet's addresses, or it signs the binding message).
CREATE TABLE "agent_id_binds" (
	"id" text PRIMARY KEY NOT NULL,
	"wallet" text NOT NULL,
	"name" text NOT NULL,
	"status" text DEFAULT 'pending' NOT NULL,
	"url" text,
	"pairing_code" text,
	"expires_at" timestamp with time zone NOT NULL,
	"label" text,
	"owner" text,
	"wallets" text[],
	"proof" text,
	"agent_id" text,
	"error" text,
	"ip" text,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE INDEX "agent_id_binds_wallet_idx" ON "agent_id_binds" USING btree ("wallet");
--> statement-breakpoint

-- Views: each person who saw a post (or a gossip message) on Orvyn Social, once. Authors don't count.
ALTER TABLE "social_posts" ADD COLUMN "view_count" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
CREATE TABLE "social_post_views" (
	"post_id" bigint NOT NULL,
	"viewer" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "social_post_views_pk" PRIMARY KEY("post_id", "viewer")
);
--> statement-breakpoint
ALTER TABLE "gossip_messages" ADD COLUMN "view_count" integer DEFAULT 0 NOT NULL;--> statement-breakpoint
CREATE TABLE "gossip_views" (
	"message_id" text NOT NULL,
	"viewer" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	CONSTRAINT "gossip_views_pk" PRIMARY KEY("message_id", "viewer")
);
