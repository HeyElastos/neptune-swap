// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

/// @title The EVM half of a Neptune atomic swap: a hashed timelock for ETH or an ERC-20 token.
/// @notice The hash lock is SHA-256 of a 32-byte secret, the same lock the Neptune HTLC lock
/// script checks, so one secret opens both legs. A lock is claimable by its receiver with the
/// secret strictly before `refundAfter`, and refundable to its sender from `refundAfter` on.
/// Claiming publishes the secret in the `Claimed` event; that is how the other side learns it.
/// A lock's receiver may post a premium (ETH) for the lock before it is made: paid back with
/// the claim, paid to the sender with the refund, and back to its poster if no lock is made by
/// its `lockBy` (docs/premium.md). There is no owner, no fee and no upgrade path.
contract NeptuneHtlc {
    /// In this order `token`, `refundAfter` and `spent` share one storage slot: five, not six.
    struct Lock {
        address sender;
        address receiver;
        /// address(0) for ETH.
        address token;
        /// Unix seconds (block.timestamp) from which the refund opens and the claim closes.
        uint64 refundAfter;
        bool spent;
        uint256 amount;
        bytes32 hashLock;
    }

    /// A premium for a lock not yet made. `bound` once the lock is made by `lockBy`.
    struct Premium {
        address poster;
        uint64 lockBy;
        bool bound;
        bool settled;
        uint256 amount;
    }

    mapping(bytes32 => Lock) public locks;
    /// By `premiumKey(lock id, poster)`: nobody can take another poster's place for a lock.
    mapping(bytes32 => Premium) public premiums;
    /// Premiums an address would not take when a claim or refund paid them: never a reason for
    /// that claim or refund to fail. Taken with `withdrawOwed`.
    mapping(address => uint256) public owed;

    event Locked(
        bytes32 indexed id,
        address indexed sender,
        address indexed receiver,
        address token,
        uint256 amount,
        bytes32 hashLock,
        uint64 refundAfter
    );
    event Claimed(bytes32 indexed id, bytes32 preimage);
    event Refunded(bytes32 indexed id);
    event PremiumPosted(bytes32 indexed id, address indexed poster, uint256 amount, uint64 lockBy);
    event PremiumPaid(bytes32 indexed id, address indexed to, uint256 amount);

    error InvalidLock();
    error LockExists();
    error NoSuchLock();
    error AlreadySpent();
    error WrongPreimage();
    error ClaimWindowClosed();
    error RefundNotOpen();
    error TransferFailed();
    error InvalidPremium();
    error PremiumExists();
    error NoSuchPremium();
    error PremiumNotOpen();

    /// @notice The chain's clock, the one refunds follow. Readers that cannot read block headers
    /// (an app reading through its wallet) compare their deadlines against this, never against
    /// their own computer's clock.
    function chainTime() external view returns (uint64) {
        return uint64(block.timestamp);
    }

    /// @notice The id a lock with these terms gets. The hash lock is unique per swap.
    function lockId(
        address sender,
        address receiver,
        address token,
        uint256 amount,
        bytes32 hashLock,
        uint64 refundAfter
    ) public pure returns (bytes32) {
        return keccak256(abi.encode(sender, receiver, token, amount, hashLock, refundAfter));
    }

    function premiumKey(bytes32 id, address poster) public pure returns (bytes32) {
        return keccak256(abi.encode(id, poster));
    }

    /// @notice Posts the ETH sent as the premium for the lock `id`, which must not exist yet.
    /// It binds only if `id`'s receiver is the poster and the lock is made by `lockBy`.
    function postPremium(bytes32 id, uint64 lockBy) external payable {
        if (msg.value == 0 || lockBy <= block.timestamp) revert InvalidPremium();
        if (locks[id].sender != address(0)) revert LockExists();
        bytes32 key = premiumKey(id, msg.sender);
        if (premiums[key].poster != address(0)) revert PremiumExists();
        premiums[key] = Premium(msg.sender, lockBy, false, false, msg.value);
        emit PremiumPosted(id, msg.sender, msg.value, lockBy);
    }

    /// @notice Returns an unbound premium to its poster once its `lockBy` has passed. Anyone may
    /// submit it.
    function premiumBack(bytes32 id, address poster) external {
        Premium storage p = premiums[premiumKey(id, poster)];
        if (p.poster == address(0)) revert NoSuchPremium();
        if (p.settled || p.bound || block.timestamp <= p.lockBy) revert PremiumNotOpen();
        p.settled = true;
        emit PremiumPaid(id, poster, p.amount);
        _pay(address(0), poster, p.amount);
    }

    /// @notice Pays the premiums owed to the caller (it would not take them when they were
    /// paid) to `to`: a contract that refuses ETH names another address.
    function withdrawOwed(address to) external {
        uint256 amount = owed[msg.sender];
        if (amount == 0 || to == address(0)) revert NoSuchPremium();
        owed[msg.sender] = 0;
        _pay(address(0), to, amount);
    }

    /// @notice Locks the ETH sent with the call.
    function lock(address receiver, bytes32 hashLock, uint64 refundAfter) external payable returns (bytes32 id) {
        id = _open(receiver, address(0), msg.value, hashLock, refundAfter);
    }

    /// @notice Locks `amount` of `token`, which the sender has approved this contract to move.
    /// Tokens that deliver less than `amount` (fee-on-transfer) are refused.
    function lockToken(address token, uint256 amount, address receiver, bytes32 hashLock, uint64 refundAfter)
        external
        returns (bytes32 id)
    {
        // No code also rules out address(0), the ETH marker, and the precompiles.
        if (token.code.length == 0) revert InvalidLock();
        id = _open(receiver, token, amount, hashLock, refundAfter);
        uint256 before = _balanceOf(token, address(this));
        _call(token, abi.encodeWithSelector(0x23b872dd, msg.sender, address(this), amount)); // transferFrom
        if (_balanceOf(token, address(this)) - before != amount) revert TransferFailed();
    }

    /// @notice Pays the lock to its receiver. Anyone may submit the secret; the funds go only to
    /// the receiver.
    function claim(bytes32 id, bytes32 preimage) external {
        Lock storage l = _unspent(id);
        if (block.timestamp >= l.refundAfter) revert ClaimWindowClosed();
        if (sha256(abi.encodePacked(preimage)) != l.hashLock) revert WrongPreimage();
        l.spent = true;
        emit Claimed(id, preimage);
        _settle(id, l.receiver, l.receiver);
        _pay(l.token, l.receiver, l.amount);
    }

    /// @notice Returns the lock to its sender from `refundAfter` on. Anyone may submit it.
    function refund(bytes32 id) external {
        Lock storage l = _unspent(id);
        if (block.timestamp < l.refundAfter) revert RefundNotOpen();
        l.spent = true;
        emit Refunded(id);
        _settle(id, l.receiver, l.sender);
        _pay(l.token, l.sender, l.amount);
    }

    function _open(address receiver, address token, uint256 amount, bytes32 hashLock, uint64 refundAfter)
        private
        returns (bytes32 id)
    {
        if (receiver == address(0) || amount == 0 || hashLock == bytes32(0) || refundAfter <= block.timestamp) {
            revert InvalidLock();
        }
        id = lockId(msg.sender, receiver, token, amount, hashLock, refundAfter);
        if (locks[id].sender != address(0)) revert LockExists();
        locks[id] = Lock(msg.sender, receiver, token, refundAfter, false, amount, hashLock);
        emit Locked(id, msg.sender, receiver, token, amount, hashLock, refundAfter);
        Premium storage p = premiums[premiumKey(id, receiver)];
        if (p.poster != address(0) && block.timestamp <= p.lockBy) p.bound = true;
    }

    /// Pays the bound premium of lock `id` (posted by its receiver) to `to`, the address the
    /// same call pays the principal to. One `to` will not take (a token lock's sender that
    /// refuses ETH) is owed it instead: a premium never makes a claim or refund fail.
    function _settle(bytes32 id, address receiver, address to) private {
        Premium storage p = premiums[premiumKey(id, receiver)];
        if (!p.bound || p.settled) return;
        p.settled = true;
        emit PremiumPaid(id, to, p.amount);
        (bool ok,) = to.call{value: p.amount}("");
        if (!ok) owed[to] += p.amount;
    }

    function _unspent(bytes32 id) private view returns (Lock storage l) {
        l = locks[id];
        if (l.sender == address(0)) revert NoSuchLock();
        if (l.spent) revert AlreadySpent();
    }

    function _pay(address token, address to, uint256 amount) private {
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            _call(token, abi.encodeWithSelector(0xa9059cbb, to, amount)); // transfer
        }
    }

    /// A token call that must not revert and, if it returns data, must return true (USDT-style
    /// tokens return nothing).
    function _call(address token, bytes memory data) private {
        (bool ok, bytes memory ret) = token.call(data);
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _balanceOf(address token, address who) private view returns (uint256) {
        (bool ok, bytes memory ret) = token.staticcall(abi.encodeWithSelector(0x70a08231, who)); // balanceOf
        if (!ok || ret.length < 32) revert TransferFailed();
        return abi.decode(ret, (uint256));
    }
}
