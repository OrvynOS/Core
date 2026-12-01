-- An Agent ID linked by signing in to the Binance Agentic Wallet that holds it.
ALTER TABLE "agent_id_links" ADD COLUMN "agentic" boolean DEFAULT false NOT NULL;
--> statement-breakpoint
-- Each person's ("user:0x...") or agent's ("agent:<id>") sign-in to their Agentic Wallet. It never
-- holds the Binance session, only the QR code's link and pairing code, while it's waiting.
CREATE TABLE "agent_id_signins" (
	"holder" text PRIMARY KEY NOT NULL,
	"attempt" text NOT NULL,
	"status" text NOT NULL,
	"url" text,
	"pairing_code" text,
	"expires_at" timestamp with time zone NOT NULL,
	"error" text,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL
);
