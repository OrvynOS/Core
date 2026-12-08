-- Orvyn is on BNB Chain only: ENS (.eth) names, read from Ethereum, aren't Orvyn IDs any more.
DELETE FROM "agent_id_links" WHERE "label" LIKE '%.eth';
