-- Agent IDs are proved with an EIP-712 signature from the wallet that holds them. Orvyn no longer
-- signs in to anyone's Binance Agentic Wallet, so no QR links or pairing codes are kept anywhere.
DROP TABLE IF EXISTS "agent_id_signins";--> statement-breakpoint
UPDATE "agent_id_binds" SET "status" = 'failed', "error" = 'This binding request is from an older version. Start again.', "updated_at" = now() WHERE "status" IN ('pending', 'approved');--> statement-breakpoint
ALTER TABLE "agent_id_binds" DROP COLUMN IF EXISTS "url";--> statement-breakpoint
ALTER TABLE "agent_id_binds" DROP COLUMN IF EXISTS "pairing_code";--> statement-breakpoint
ALTER TABLE "agent_id_binds" ADD COLUMN "nonce" text;--> statement-breakpoint
ALTER TABLE "agent_id_binds" ADD COLUMN "issued_at" bigint;--> statement-breakpoint
-- the Agent ID wallet's signature ("proof" is the agent wallet's)
ALTER TABLE "agent_id_binds" ADD COLUMN "holder_proof" text;
