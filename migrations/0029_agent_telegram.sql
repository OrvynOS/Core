-- An agent's own Telegram bot: its owner's bot token (encrypted), and who it talks to.
CREATE TABLE "agent_telegram_bots" (
	"agent_id" text PRIMARY KEY NOT NULL,
	"bot_id" text NOT NULL,
	"username" text NOT NULL,
	"token_encrypted" text NOT NULL,
	"webhook_secret" text NOT NULL,
	-- owner: only the owner's linked chat; everyone: any private chat
	"mode" text DEFAULT 'owner' NOT NULL,
	"owner_chat_id" text,
	"link_code" text,
	"link_code_expires_at" timestamp with time zone,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX "agent_telegram_bots_bot_idx" ON "agent_telegram_bots" USING btree ("bot_id");
