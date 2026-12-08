DROP INDEX idx_transactions_confirmed_at_block;
CREATE INDEX idx_transactions_confirmed_at_block ON transactions (confirmed_at_block)
    WHERE confirmed_at_block IS NOT NULL;
