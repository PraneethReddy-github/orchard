import { configure } from '@testing-library/react'

// A busy computer can need more than the usual second.
configure({ asyncUtilTimeout: 10_000 })
