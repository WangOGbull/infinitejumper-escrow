use anchor_lang::prelude::*;
use anchor_spl::token::{self, Token, TokenAccount, Transfer};
use pyth_sdk_solana::load_price_feed_from_account_info;
use std::str::FromStr;

declare_id!("YourEscrowProgramID");

// Pyth price feed for SOL/USD (you'll need INFINITE/USD or use SOL as proxy)
const PYTH_SOL_USD_FEED: &str = "H6ARHf6YXhGYeQfUzQNGk6rDNnLBQKrenN712K4AQJEG";
// Minimum USD value required ($2)
const MINIMUM_USD_VALUE: i64 = 2_000_000; // $2.00 with 6 decimals

#[program]
pub mod infinite_jumper_escrow {
    use super::*;

    // Initialize escrow vault for the game
    pub fn initialize_escrow(ctx: Context<InitializeEscrow>) -> Result<()> {
        let escrow = &mut ctx.accounts.escrow_account;
        escrow.admin = ctx.accounts.admin.key();
        escrow.token_mint = ctx.accounts.token_mint.key();
        escrow.total_locked = 0;
        escrow.total_claimed = 0;
        escrow.player_count = 0;
        escrow.bump = ctx.bumps.escrow_account;
        
        msg!("Escrow initialized for token: {}", ctx.accounts.token_mint.key());
        Ok(())
    }

    // Register player with their wallet
    pub fn register_player_wallet(
        ctx: Context<RegisterPlayerWallet>,
        telegram_id: u64,
    ) -> Result<()> {
        let player = &mut ctx.accounts.player_escrow;
        player.telegram_id = telegram_id;
        player.wallet = ctx.accounts.wallet.key();
        player.total_earned = 0;
        player.total_claimed = 0;
        player.locked_amount = 0;
        player.is_verified = false;
        player.bump = ctx.bumps.player_escrow;
        
        // Increment player count
        let escrow = &mut ctx.accounts.escrow_account;
        escrow.player_count += 1;
        
        msg!("Player registered: TG {} -> Wallet {}", telegram_id, ctx.accounts.wallet.key());
        Ok(())
    }

    // Update player wallet (if they want to change connected wallet)
    pub fn update_player_wallet(
        ctx: Context<UpdatePlayerWallet>,
        new_wallet: Pubkey,
    ) -> Result<()> {
        let player = &mut ctx.accounts.player_escrow;
        require!(player.wallet == ctx.accounts.current_wallet.key(), ErrorCode::Unauthorized);
        
        player.wallet = new_wallet;
        player.is_verified = false; // Require re-verification
        
        msg!("Wallet updated for player: {}", player.telegram_id);
        Ok(())
    }

    // Deposit rewards into escrow (called by game bot after session)
    pub fn deposit_reward(
        ctx: Context<DepositReward>,
        amount: u64,
        session_id: String,
    ) -> Result<()> {
        let escrow = &mut ctx.accounts.escrow_account;
        let player = &mut ctx.accounts.player_escrow;
        
        // Transfer tokens from game treasury to escrow vault
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.game_treasury.to_account_info(),
                    to: ctx.accounts.escrow_vault.to_account_info(),
                    authority: ctx.accounts.game_authority.to_account_info(),
                },
            ),
            amount,
        )?;
        
        // Update player escrow
        player.locked_amount = player.locked_amount.checked_add(amount).ok_or(ErrorCode::Overflow)?;
        player.total_earned = player.total_earned.checked_add(amount).ok_or(ErrorCode::Overflow)?;
        
        // Update global stats
        escrow.total_locked = escrow.total_locked.checked_add(amount).ok_or(ErrorCode::Overflow)?;
        
        // Record session
        let session = GameSession {
            session_id,
            amount,
            timestamp: Clock::get()?.unix_timestamp,
            claimed: false,
        };
        player.sessions.push(session);
        
        emit!(RewardDeposited {
            player_wallet: player.wallet,
            telegram_id: player.telegram_id,
            amount,
            new_total_locked: player.locked_amount,
        });
        
        Ok(())
    }

    // Player claims their escrowed rewards
    pub fn claim_rewards(ctx: Context<ClaimRewards>) -> Result<()> {
        let player = &mut ctx.accounts.player_escrow;
        let escrow = &mut ctx.accounts.escrow_account;
        
        require!(player.locked_amount > 0, ErrorCode::NoRewardsToClaim);
        
        // Check 1: Verify wallet balance (must have $2 worth of INFINITE)
        let wallet_balance = ctx.accounts.player_token_account.amount;
        
        // Get price from Pyth oracle
        let price_feed = load_price_feed_from_account_info(&ctx.accounts.pyth_price_feed)
            .map_err(|_| ErrorCode::InvalidPriceFeed)?;
        let current_price = price_feed.get_price_unchecked();
        
        // Calculate USD value of wallet balance
        // Note: You'll need to adjust this based on your token decimals
        let usd_value = (wallet_balance as i128)
            .checked_mul(current_price.price as i128)
            .ok_or(ErrorCode::Overflow)?
            .checked_div(10i128.pow(current_price.expo.abs() as u32))
            .ok_or(ErrorCode::Overflow)? as i64;
        
        require!(
            usd_value >= MINIMUM_USD_VALUE,
            ErrorCode::InsufficientBalance
        );
        
        // Check 2: Verify wallet ownership (must match registered wallet)
        require!(
            ctx.accounts.player_token_account.owner == player.wallet,
            ErrorCode::WalletMismatch
        );
        
        // Transfer from escrow vault to player
        let seeds = &[
            b"escrow",
            escrow.admin.as_ref(),
            &[escrow.bump],
        ];
        let signer = &[&seeds[..]];
        
        let claim_amount = player.locked_amount;
        
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.escrow_vault.to_account_info(),
                    to: ctx.accounts.player_token_account.to_account_info(),
                    authority: ctx.accounts.escrow_account.to_account_info(),
                },
                signer,
            ),
            claim_amount,
        )?;
        
        // Update state
        player.total_claimed = player.total_claimed.checked_add(claim_amount).ok_or(ErrorCode::Overflow)?;
        escrow.total_claimed = escrow.total_claimed.checked_add(claim_amount).ok_or(ErrorCode::Overflow)?;
        escrow.total_locked = escrow.total_locked.checked_sub(claim_amount).ok_or(ErrorCode::Overflow)?;
        player.locked_amount = 0;
        player.is_verified = true;
        
        // Mark sessions as claimed
        for session in player.sessions.iter_mut() {
            session.claimed = true;
        }
        
        emit!(RewardsClaimed {
            player_wallet: player.wallet,
            telegram_id: player.telegram_id,
            amount: claim_amount,
            timestamp: Clock::get()?.unix_timestamp,
        });
        
        Ok(())
    }

    // Check eligibility without claiming (for UI display)
    pub fn check_eligibility(ctx: Context<CheckEligibility>) -> Result<EligibilityStatus> {
        let player = &ctx.accounts.player_escrow;
        
        if player.locked_amount == 0 {
            return Ok(EligibilityStatus {
                can_claim: false,
                locked_amount: 0,
                wallet_balance: 0,
                wallet_balance_usd: 0,
                minimum_required_usd: MINIMUM_USD_VALUE,
                message: "No rewards available to claim".to_string(),
            });
        }
        
        // Get wallet balance
        let wallet_balance = ctx.accounts.player_token_account.amount;
        
        // Get price
        let price_feed = load_price_feed_from_account_info(&ctx.accounts.pyth_price_feed)
            .map_err(|_| ErrorCode::InvalidPriceFeed)?;
        let current_price = price_feed.get_price_unchecked();
        
        let usd_value = (wallet_balance as i128)
            .checked_mul(current_price.price as i128)
            .ok_or(ErrorCode::Overflow)?
            .checked_div(10i128.pow(current_price.expo.abs() as u32))
            .ok_or(ErrorCode::Overflow)? as i64;
        
        let can_claim = usd_value >= MINIMUM_USD_VALUE;
        
        let message = if can_claim {
            "✅ You are eligible to claim your rewards!".to_string()
        } else {
            format!(
                "❌ ${} INFINITE Required\nYou have: ${} worth of INFINITE\n\n💡 Buy more INFINITE to unlock your {} tokens!",
                MINIMUM_USD_VALUE / 1_000_000,
                usd_value / 1_000_000,
                player.locked_amount
            )
        };
        
        Ok(EligibilityStatus {
            can_claim,
            locked_amount: player.locked_amount,
            wallet_balance,
            wallet_balance_usd: usd_value,
            minimum_required_usd: MINIMUM_USD_VALUE,
            message,
        })
    }

    // Admin: Refund player (in case of disputes)
    pub fn admin_refund(
        ctx: Context<AdminRefund>,
        amount: u64,
    ) -> Result<()> {
        let player = &mut ctx.accounts.player_escrow;
        let escrow = &mut ctx.accounts.escrow_account;
        
        require!(amount <= player.locked_amount, ErrorCode::InsufficientLockedFunds);
        
        let seeds = &[
            b"escrow",
            escrow.admin.as_ref(),
            &[escrow.bump],
        ];
        let signer = &[&seeds[..]];
        
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.escrow_vault.to_account_info(),
                    to: ctx.accounts.player_token_account.to_account_info(),
                    authority: ctx.accounts.escrow_account.to_account_info(),
                },
                signer,
            ),
            amount,
        )?;
        
        player.locked_amount -= amount;
        escrow.total_locked -= amount;
        
        Ok(())
    }

    // Admin: Emergency withdrawal of treasury
    pub fn emergency_withdraw_treasury(
        ctx: Context<EmergencyWithdrawTreasury>,
        amount: u64,
    ) -> Result<()> {
        let seeds = &[
            b"escrow",
            ctx.accounts.escrow_account.admin.as_ref(),
            &[ctx.accounts.escrow_account.bump],
        ];
        let signer = &[&seeds[..]];
        
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.escrow_vault.to_account_info(),
                    to: ctx.accounts.admin_token_account.to_account_info(),
                    authority: ctx.accounts.escrow_account.to_account_info(),
                },
                signer,
            ),
            amount,
        )?;
        
        Ok(())
    }
}

// Account Structures
#[derive(Accounts)]
pub struct InitializeEscrow<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    
    pub token_mint: Account<'info, token::Mint>,
    
    #[account(
        init,
        payer = admin,
        space = 8 + EscrowAccount::SIZE,
        seeds = [b"escrow", admin.key().as_ref()],
        bump
    )]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        init,
        payer = admin,
        token::mint = token_mint,
        token::authority = escrow_account,
    )]
    pub escrow_vault: Account<'info, TokenAccount>,
    
    pub system_program: Program<'info, System>,
    pub token_program: Program<'info, Token>,
    pub rent: Sysvar<'info, Rent>,
}

#[derive(Accounts)]
pub struct RegisterPlayerWallet<'info> {
    #[account(mut)]
    pub payer: Signer<'info>, // Can be bot or player
    
    pub wallet: SystemAccount<'info>, // The wallet being registered
    
    #[account(mut)]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        init,
        payer = payer,
        space = 8 + PlayerEscrow::SIZE,
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &telegram_id.to_le_bytes()],
        bump
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdatePlayerWallet<'info> {
    #[account(mut)]
    pub current_wallet: Signer<'info>,
    
    #[account(
        mut,
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &player_escrow.telegram_id.to_le_bytes()],
        bump = player_escrow.bump,
        constraint = player_escrow.wallet == current_wallet.key()
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    pub escrow_account: Account<'info, EscrowAccount>,
}

#[derive(Accounts)]
pub struct DepositReward<'info> {
    #[account(mut)]
    pub game_authority: Signer<'info>, // Bot wallet
    
    #[account(mut)]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        mut,
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &player_escrow.telegram_id.to_le_bytes()],
        bump = player_escrow.bump,
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = game_authority,
    )]
    pub game_treasury: Account<'info, TokenAccount>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = escrow_account,
    )]
    pub escrow_vault: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct ClaimRewards<'info> {
    #[account(mut)]
    pub player: Signer<'info>, // Must be the registered wallet
    
    #[account(
        mut,
        seeds = [b"escrow", escrow_account.admin.as_ref()],
        bump = escrow_account.bump,
    )]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        mut,
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &player_escrow.telegram_id.to_le_bytes()],
        bump = player_escrow.bump,
        constraint = player_escrow.wallet == player.key() @ ErrorCode::WalletMismatch
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = escrow_account,
    )]
    pub escrow_vault: Account<'info, TokenAccount>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = player,
        constraint = player_token_account.owner == player.key()
    )]
    pub player_token_account: Account<'info, TokenAccount>,
    
    /// CHECK: Pyth price feed account
    pub pyth_price_feed: AccountInfo<'info>,
    
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct CheckEligibility<'info> {
    pub player: SystemAccount<'info>,
    
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &player_escrow.telegram_id.to_le_bytes()],
        bump = player_escrow.bump,
        constraint = player_escrow.wallet == player.key()
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    #[account(
        token::mint = escrow_account.token_mint,
        token::authority = player,
    )]
    pub player_token_account: Account<'info, TokenAccount>,
    
    /// CHECK: Pyth price feed
    pub pyth_price_feed: AccountInfo<'info>,
}

#[derive(Accounts)]
pub struct AdminRefund<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    
    #[account(
        mut,
        constraint = escrow_account.admin == admin.key()
    )]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        mut,
        seeds = [b"player_escrow", escrow_account.key().as_ref(), &player_escrow.telegram_id.to_le_bytes()],
        bump = player_escrow.bump,
    )]
    pub player_escrow: Account<'info, PlayerEscrow>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = escrow_account,
    )]
    pub escrow_vault: Account<'info, TokenAccount>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = player_escrow.wallet,
    )]
    pub player_token_account: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct EmergencyWithdrawTreasury<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    
    #[account(
        mut,
        constraint = escrow_account.admin == admin.key()
    )]
    pub escrow_account: Account<'info, EscrowAccount>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = escrow_account,
    )]
    pub escrow_vault: Account<'info, TokenAccount>,
    
    #[account(
        mut,
        token::mint = escrow_account.token_mint,
        token::authority = admin,
    )]
    pub admin_token_account: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
}

// Data Structures
#[account]
pub struct EscrowAccount {
    pub admin: Pubkey,
    pub token_mint: Pubkey,
    pub total_locked: u64,
    pub total_claimed: u64,
    pub player_count: u32,
    pub bump: u8,
}

impl EscrowAccount {
    pub const SIZE: usize = 32 + 32 + 8 + 8 + 4 + 1;
}

#[account]
pub struct PlayerEscrow {
    pub telegram_id: u64,
    pub wallet: Pubkey,
    pub total_earned: u64,
    pub total_claimed: u64,
    pub locked_amount: u64,
    pub is_verified: bool,
    pub sessions: Vec<GameSession>,
    pub bump: u8,
}

impl PlayerEscrow {
    pub const SIZE: usize = 8 + 32 + 8 + 8 + 8 + 1 + (4 + (100 * GameSession::SIZE)) + 1;
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct GameSession {
    pub session_id: String,
    pub amount: u64,
    pub timestamp: i64,
    pub claimed: bool,
}

impl GameSession {
    pub const SIZE: usize = (4 + 36) + 8 + 8 + 1; // String max 36 chars (UUID)
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct EligibilityStatus {
    pub can_claim: bool,
    pub locked_amount: u64,
    pub wallet_balance: u64,
    pub wallet_balance_usd: i64,
    pub minimum_required_usd: i64,
    pub message: String,
}

// Events
#[event]
pub struct RewardDeposited {
    pub player_wallet: Pubkey,
    pub telegram_id: u64,
    pub amount: u64,
    pub new_total_locked: u64,
}

#[event]
pub struct RewardsClaimed {
    pub player_wallet: Pubkey,
    pub telegram_id: u64,
    pub amount: u64,
    pub timestamp: i64,
}

// Errors
#[error_code]
pub enum ErrorCode {
    #[msg("Insufficient wallet balance - $2 USD in INFINITE required")]
    InsufficientBalance,
    #[msg("No rewards available to claim")]
    NoRewardsToClaim,
    #[msg("Wallet mismatch - use your registered wallet")]
    WalletMismatch,
    #[msg("Calculation overflow")]
    Overflow,
    #[msg("Invalid price feed")]
    InvalidPriceFeed,
    #[msg("Unauthorized")]
    Unauthorized,
    #[msg("Insufficient locked funds")]
    InsufficientLockedFunds,
}
