use anchor_lang::prelude::*;
use anchor_lang::solana_program::entrypoint::MAX_PERMITTED_DATA_INCREASE;
use anchor_lang::solana_program::hash::hash;
use anchor_lang::solana_program::program::invoke;
use anchor_lang::solana_program::system_instruction;

declare_id!("D14EC3f5go5eQnAawpkC396DmnG31jPQqWoNsgR4UNy7");

/// Bytes reserved at the front of the account for the header.
/// 8 (discriminator) + 120 (fields) = 128. The site payload starts at byte 128.
pub const HEADER_LEN: usize = 128;

/// Encoding tags stored in the header so a reader knows what to do with the bytes.
pub const ENCODING_IDENTITY: u8 = 0;
pub const ENCODING_GZIP: u8 = 1;

#[program]
pub mod onchain_site {
    use super::*;

    /// Step 1. Create the site account with ONLY the header allocated.
    ///
    /// Anchor initializes accounts through a CPI to the System Program, and Solana
    /// caps CPI-created accounts at 10,240 bytes. We sidestep that entirely by
    /// allocating 128 bytes here and growing later — see `grow`.
    pub fn initialize(
        ctx: Context<Initialize>,
        name: [u8; 32],
        total_len: u32,
        content_hash: [u8; 32],
        encoding: u8,
        mime: u8,
    ) -> Result<()> {
        require!(total_len > 0, SiteError::EmptySite);
        require!(
            encoding == ENCODING_IDENTITY || encoding == ENCODING_GZIP,
            SiteError::BadEncoding
        );

        let site = &mut ctx.accounts.site;
        site.authority = ctx.accounts.authority.key();
        site.name = name;
        site.content_hash = content_hash;
        site.total_len = total_len;
        site.written_len = 0;
        site.encoding = encoding;
        site.mime = mime;
        site.finalized = false;
        site.bump = ctx.bumps.site;
        site.reserved = [0u8; 12];

        msg!(
            "site initialized: {} bytes to allocate, encoding={}",
            total_len,
            encoding
        );
        Ok(())
    }

    /// Step 2. Grow the account toward its target size.
    ///
    /// A program may only extend an account by MAX_PERMITTED_DATA_INCREASE (10,240)
    /// bytes per instruction, so this is called repeatedly — once per 10KB — each in
    /// its own transaction. It also tops up lamports so the account stays rent exempt
    /// at the new size.
    pub fn grow(ctx: Context<Grow>) -> Result<()> {
        let target = HEADER_LEN + ctx.accounts.site.total_len as usize;
        let info = ctx.accounts.site.to_account_info();
        let current = info.data_len();

        require!(current < target, SiteError::AlreadyFullSize);

        let new_len = std::cmp::min(target, current + MAX_PERMITTED_DATA_INCREASE);

        // Top up rent for the larger account before resizing.
        let rent = Rent::get()?;
        let required = rent.minimum_balance(new_len);
        let held = info.lamports();
        if required > held {
            invoke(
                &system_instruction::transfer(
                    ctx.accounts.payer.key,
                    info.key,
                    required - held,
                ),
                &[
                    ctx.accounts.payer.to_account_info(),
                    info.clone(),
                    ctx.accounts.system_program.to_account_info(),
                ],
            )?;
        }

        info.resize(new_len)?;
        msg!("grew {} -> {} (target {})", current, new_len, target);
        Ok(())
    }

    /// Step 3. Write one chunk of the site at a byte offset.
    ///
    /// Chunks are bounded by Solana's 1,232-byte transaction limit, not by anything
    /// here — after signatures, account keys, and the blockhash there is room for
    /// roughly 900 bytes of payload. The client picks the chunk size; this just
    /// bounds-checks and copies.
    pub fn write_chunk(ctx: Context<WriteChunk>, offset: u32, data: Vec<u8>) -> Result<()> {
        require!(!ctx.accounts.site.finalized, SiteError::AlreadyFinalized);
        require!(!data.is_empty(), SiteError::EmptyChunk);

        let start = offset as usize;
        let end = start
            .checked_add(data.len())
            .ok_or(SiteError::OutOfBounds)?;
        require!(
            end <= ctx.accounts.site.total_len as usize,
            SiteError::OutOfBounds
        );

        let info = ctx.accounts.site.to_account_info();
        require!(
            HEADER_LEN + end <= info.data_len(),
            SiteError::NotGrownYet
        );

        // Write straight into the raw account bytes. We never Borsh-deserialize the
        // payload, which is what keeps this under the 32KB BPF heap limit no matter
        // how large the site gets.
        {
            let mut raw = info.try_borrow_mut_data()?;
            raw[HEADER_LEN + start..HEADER_LEN + end].copy_from_slice(&data);
        }

        let site = &mut ctx.accounts.site;
        if end as u32 > site.written_len {
            site.written_len = end as u32;
        }
        Ok(())
    }

    /// Step 4. Seal the site. After this, `write_chunk` is rejected.
    pub fn finalize(ctx: Context<Finalize>) -> Result<()> {
        let site = &mut ctx.accounts.site;
        require!(!site.finalized, SiteError::AlreadyFinalized);
        require!(
            site.written_len == site.total_len,
            SiteError::IncompleteUpload
        );
        site.finalized = true;
        msg!("site finalized: {} bytes", site.total_len);
        Ok(())
    }

    /// Optional. Recompute sha256 over the stored bytes on-chain and compare it to
    /// the hash committed at `initialize`. Proves the chain holds exactly the file
    /// you meant to upload, with no trust in the uploader.
    ///
    /// Hashing tens of KB costs real compute — send a
    /// ComputeBudgetProgram.setComputeUnitLimit instruction alongside this one.
    pub fn verify(ctx: Context<Verify>) -> Result<()> {
        let site = &ctx.accounts.site;
        let info = site.to_account_info();
        let raw = info.try_borrow_data()?;
        let payload = &raw[HEADER_LEN..HEADER_LEN + site.total_len as usize];

        let computed = hash(payload).to_bytes();
        require!(computed == site.content_hash, SiteError::HashMismatch);

        msg!("hash verified on-chain over {} bytes", site.total_len);
        Ok(())
    }

    /// Tear the site down and return every lamport of rent to the authority.
    pub fn close_site(_ctx: Context<CloseSite>) -> Result<()> {
        Ok(())
    }
}

#[derive(Accounts)]
#[instruction(name: [u8; 32])]
pub struct Initialize<'info> {
    #[account(
        init,
        payer = authority,
        space = HEADER_LEN,
        seeds = [b"site", authority.key().as_ref(), name.as_ref()],
        bump
    )]
    pub site: Account<'info, Site>,
    #[account(mut)]
    pub authority: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Grow<'info> {
    #[account(
        mut,
        seeds = [b"site", site.authority.as_ref(), site.name.as_ref()],
        bump = site.bump,
        has_one = authority
    )]
    pub site: Account<'info, Site>,
    pub authority: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct WriteChunk<'info> {
    #[account(
        mut,
        seeds = [b"site", site.authority.as_ref(), site.name.as_ref()],
        bump = site.bump,
        has_one = authority
    )]
    pub site: Account<'info, Site>,
    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct Finalize<'info> {
    #[account(
        mut,
        seeds = [b"site", site.authority.as_ref(), site.name.as_ref()],
        bump = site.bump,
        has_one = authority
    )]
    pub site: Account<'info, Site>,
    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct Verify<'info> {
    #[account(
        seeds = [b"site", site.authority.as_ref(), site.name.as_ref()],
        bump = site.bump
    )]
    pub site: Account<'info, Site>,
}

#[derive(Accounts)]
pub struct CloseSite<'info> {
    #[account(
        mut,
        seeds = [b"site", site.authority.as_ref(), site.name.as_ref()],
        bump = site.bump,
        has_one = authority,
        close = authority
    )]
    pub site: Account<'info, Site>,
    #[account(mut)]
    pub authority: Signer<'info>,
}

/// Header stored in bytes 0..128. Everything after byte 128 is the raw site.
#[account]
pub struct Site {
    pub authority: Pubkey,      // 32
    pub name: [u8; 32],         // 32
    pub content_hash: [u8; 32], // 32 — sha256 of the stored bytes
    pub total_len: u32,         //  4 — target payload size
    pub written_len: u32,       //  4 — high-water mark of bytes written
    pub encoding: u8,           //  1 — 0 identity, 1 gzip
    pub mime: u8,               //  1 — 0 text/html
    pub finalized: bool,        //  1
    pub bump: u8,               //  1
    pub reserved: [u8; 12],     // 12 — pads the header to exactly 128 bytes
}

#[error_code]
pub enum SiteError {
    #[msg("total_len must be greater than zero")]
    EmptySite,
    #[msg("encoding must be 0 (identity) or 1 (gzip)")]
    BadEncoding,
    #[msg("account is already at its target size")]
    AlreadyFullSize,
    #[msg("chunk is empty")]
    EmptyChunk,
    #[msg("chunk would write past total_len")]
    OutOfBounds,
    #[msg("account has not been grown far enough for this offset — call grow again")]
    NotGrownYet,
    #[msg("site is finalized and can no longer be written")]
    AlreadyFinalized,
    #[msg("written_len does not yet equal total_len")]
    IncompleteUpload,
    #[msg("on-chain hash does not match the hash committed at initialize")]
    HashMismatch,
}
