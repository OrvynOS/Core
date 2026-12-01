CREATE TABLE "tcg_players" (
	"account_id" text PRIMARY KEY NOT NULL,
	"earned" integer DEFAULT 0 NOT NULL CHECK ("earned" >= 0),
	"spent" integer DEFAULT 0 NOT NULL CHECK ("spent" >= 0 AND "spent" <= "earned" + 99),
	"since_epic" integer DEFAULT 0 NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
CREATE TABLE "tcg_cards" (
	"account_id" text NOT NULL,
	"card" text NOT NULL,
	"count" integer NOT NULL CHECK ("count" > 0),
	PRIMARY KEY ("account_id", "card")
);
--> statement-breakpoint
CREATE TABLE "tcg_decks" (
	"account_id" text NOT NULL,
	"id" text NOT NULL,
	"name" text NOT NULL,
	"cards" jsonb NOT NULL,
	"updated_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("account_id", "id")
);
--> statement-breakpoint
CREATE TABLE "tcg_claims" (
	"account_id" text NOT NULL,
	"mission" text NOT NULL,
	"period" text NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("account_id", "mission", "period")
);
--> statement-breakpoint
CREATE TABLE "tcg_capsules" (
	"account_id" text NOT NULL,
	"key" text NOT NULL,
	"result" jsonb NOT NULL,
	"created_at" timestamp with time zone DEFAULT now() NOT NULL,
	PRIMARY KEY ("account_id", "key")
);
