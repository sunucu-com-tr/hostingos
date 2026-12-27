-- 0066: a second step reset by support.
--
-- `users.phone_reset_at`: support reset the confirmed number (lost phone).
-- Until the user confirms a number again, sign-in codes go by e-mail only;
-- the old number, still in the profile or the account, gets none.

alter table users add column phone_reset_at timestamptz;
