-- the second post to repost or like (more can be added at app.orvyn.cash/admin/x)
INSERT INTO "x_quest_posts" ("tweet_id", "label") VALUES ('2130360193573937362', 'Repost or like our latest post on X') ON CONFLICT ("tweet_id") DO NOTHING;
