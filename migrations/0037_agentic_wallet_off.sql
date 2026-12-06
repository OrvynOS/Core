-- The Binance Agentic Wallet capability is switched off: Orvyn no longer signs agents in to a
-- Binance Agentic Wallet or keeps their sessions. Every stored session is deleted, and the
-- capability is turned off on every agent.
DELETE FROM "binance_wallet_sessions";--> statement-breakpoint
UPDATE "agent_plugins" SET "enabled" = false WHERE "plugin_id" = 'binance-wallet';
