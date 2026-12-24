-- People who were given a company by an administrator were saved without a
-- role. They are ordinary members, as in TS, which says so at every start.
UPDATE company_memberships SET membership_role = 'operator'
  WHERE principal_type = 'user' AND membership_role IS NULL;
