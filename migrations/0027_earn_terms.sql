-- Who has accepted the risks of Orvyn Earn, and which version of them.
CREATE TABLE "earn_terms" (
	"account_id" text PRIMARY KEY NOT NULL,
	"version" integer NOT NULL,
	"accepted_at" timestamp with time zone DEFAULT now() NOT NULL
);
